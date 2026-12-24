//! Coordinator task-board pure logic (`packages/tofu-front-rs/host/src/routes/conversations.rs`
//! and `packages/tofu-front-rs/host/src/routes/conversations.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::text::{collapse_ws, is_truthy, py_json_dumps, py_repr_str, sha256_hex, strict_i64};

const PLAN_STATUSES: &[&str] = &["pending", "in_progress", "completed"];
const REASON_STATUSES: &[&str] = &["pending", "cancelled"];
const OPEN_TASK_STATUSES: &[&str] = &["pending", "in_progress"];
// These phases cannot sustain a live dispatch or dependency wait. An orphaned
// assignment can resume, so only the current read treats it as inactive.
const DEAD_DEPENDENCY_PHASES: &[&str] = &[
    "awaiting_review",
    "awaiting_delivery",
    "delivered",
    "held",
    "ended",
    "orphaned",
    "completed",
    "done",
    "failed",
    "cancelled",
    "aborted",
    "rejected",
    "blocked",
    "landed",
];

fn is_dead_dependency_phase(phase: &str) -> bool {
    DEAD_DEPENDENCY_PHASES.contains(&phase.trim())
}

const NON_ACTION_WORDS: &[&str] = &[
    "a", "an", "and", "as", "before", "continue", "follow", "handle", "it", "keep", "later",
    "monitor", "more", "need", "needs", "on", "ongoing", "proceed", "review", "same", "still",
    "stay", "the", "then", "this", "to", "up", "wait", "waiting", "work",
];

fn blocker_hint(kind: &str) -> &'static str {
    match kind {
        "active_dispatch" => {
            "name the id of a Worker assignment this board's Coordinator dispatched and that is active now (starting, queued or running)"
        }
        "blocked_by_dependency" => {
            "name the assignment this task waits on and its current grant revision that must settle; that assignment must still be running"
        }
        "needs_external_resource" => {
            "name the exact external resource, the check that proves it is present, and either ownerAction (the one concrete thing the owner does elsewhere to obtain it) or unavailable with the limit that stays unverified"
        }
        "needs_owner_decision" => {
            "name the ask_human question or guidance the answer arrives through and its question in plain language"
        }
        "next_action" => "name the concrete action a Worker can start now",
        _ => "",
    }
}

pub fn pending_help() -> String {
    let parts = [
        "active_dispatch",
        "blocked_by_dependency",
        "needs_external_resource",
        "needs_owner_decision",
        "next_action",
    ]
    .iter()
    .map(|k| format!("{k} ({})", blocker_hint(k)))
    .collect::<Vec<_>>()
    .join("; ");
    format!(
        "say what it waits for with exactly one typed blocker: {parts}. A free-text note (reason) is supplemental prose and never states the wait by itself"
    )
}

fn re_ascii_words() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[a-z']+").expect("valid"))
}

fn filled(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(v) => strict_i64(v).is_some_and(|n| n >= 1),
        None => false,
    }
}

/// What a typed blocker is missing, or None when its kind's payload is complete.
pub fn blocker_problem(blocker: &Value, blocker_payloads: &Map<String, Value>) -> Option<String> {
    let Some(obj) = blocker.as_object() else {
        return Some("is not a typed blocker object".to_owned());
    };
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let Some(req_val) = blocker_payloads.get(kind) else {
        let kinds: Vec<&str> = blocker_payloads.keys().map(String::as_str).collect();
        return Some(format!(
            "names no known blocker kind; use exactly one of {}",
            kinds.join(", ")
        ));
    };
    let req_names: Vec<&str> = req_val
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let missing: Vec<&str> = req_names
        .into_iter()
        .filter(|name| !filled(obj.get(*name)))
        .collect();
    if !missing.is_empty() {
        return Some(format!(
            "is {kind} without {}; {}",
            missing.join(" and "),
            blocker_hint(kind)
        ));
    }
    if kind == "needs_external_resource" {
        let owner_action = filled(obj.get("ownerAction"));
        let unavailable = obj.get("unavailable") == Some(&Value::Bool(true));
        if owner_action && unavailable {
            return Some(
                "is needs_external_resource with both ownerAction and unavailable; state exactly one: the owner's action, or the limit that stays unverified"
                    .to_owned(),
            );
        }
        if !owner_action && !unavailable {
            return Some(format!(
                "is needs_external_resource without ownerAction or unavailable; {}",
                blocker_hint(kind)
            ));
        }
        if unavailable && !filled(obj.get("limit")) {
            return Some(
                "is needs_external_resource unavailable without limit; state what stays unverified because the resource cannot be obtained now"
                    .to_owned(),
            );
        }
    }
    None
}

pub fn generic_action(action: &str) -> bool {
    let lower = action.to_lowercase();
    let words: Vec<&str> = re_ascii_words()
        .find_iter(&lower)
        .map(|m| m.as_str())
        .collect();
    !words.is_empty() && words.iter().all(|w| NON_ACTION_WORDS.contains(w))
}

pub fn task_is_limit(task: &Value) -> bool {
    task.get("blocker")
        .and_then(Value::as_object)
        .is_some_and(|b| {
            b.get("kind").and_then(Value::as_str) == Some("needs_external_resource")
                && b.get("unavailable") == Some(&Value::Bool(true))
        })
}

/// True when a `needs_external_resource` blocker says the wait ends only
/// through the owner's own act: an answer/choice/confirmation in this
/// conversation, an explicit owner-only marker (`owner-only`, `owner must`,
/// `本人`/`亲自`), or an owner account step (activate, register, bind, sign
/// in). Such a wait is an owner decision, not an autonomous external probe:
/// the contract requires `needs_owner_decision` with a live `questionId`, and
/// no scheduled recheck can ever satisfy it.
pub fn blocker_requires_owner_reply(blocker: &Map<String, Value>) -> bool {
    fn text_requires_owner_action(text: &str) -> bool {
        let lower = text.to_lowercase();
        let in_conversation = [
            "本对话",
            "此对话",
            "这个对话",
            "对话里",
            "对话中",
            "this conversation",
            "in this chat",
            "in chat",
            "in the conversation",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
        let reply_words = [
            "答复", "回答", "回复", "选择", "决定", "确认", "告诉", "批准", "选", "贴回", "reply",
            "answer", "choice", "choose", "decide", "confirm", "tell me", "approve",
        ];
        let owner_words = ["owner", "负责人", "用户", "user", "you", "你", "您"];
        let owner_only_markers = [
            "本人",
            "亲自",
            "owner-only",
            "owner only",
            "only the owner",
            "only owner",
            "owner must",
            "owner needs",
            "owner has to",
            "owner 自己",
            "需 owner",
            "需要 owner",
            "由 owner",
            "owner 手动",
        ];
        let account_actions = [
            "激活",
            "activate",
            "activation",
            "注册",
            "register",
            "sign up",
            "登录",
            "login",
            "log in",
            "sign in",
            "绑定",
            "bind",
        ];
        let has_reply = reply_words.iter().any(|needle| lower.contains(needle));
        let has_owner = owner_words.iter().any(|needle| lower.contains(needle));
        let owner_only = owner_only_markers
            .iter()
            .any(|needle| lower.contains(needle));
        let owner_account_step =
            has_owner && account_actions.iter().any(|needle| lower.contains(needle));
        (in_conversation && has_reply)
            || (has_owner && has_reply)
            || owner_only
            || owner_account_step
    }
    if blocker.get("requiresOwner") == Some(&Value::Bool(true))
        || blocker.get("ownerOnly") == Some(&Value::Bool(true))
    {
        return true;
    }
    ["resource", "check", "ownerAction"].iter().any(|field| {
        blocker
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(text_requires_owner_action)
    })
}

/// True when a typed blocker is an autonomously recheckable external resource
/// wait: `needs_external_resource`, not a terminal limit (`unavailable: true`),
/// and its check does not require the owner's own reply/decision.
pub fn blocker_is_recheckable_external(blocker: &Value) -> bool {
    let Some(obj) = blocker.as_object() else {
        return false;
    };
    obj.get("kind").and_then(Value::as_str) == Some("needs_external_resource")
        && obj.get("unavailable") != Some(&Value::Bool(true))
        && !blocker_requires_owner_reply(obj)
}

/// Optional read-time next-review time point: the task's contract `due`
/// (ISO 8601, the board's only scheduled time point) or an explicit
/// `nextReviewAt` / `reviewAfter` epoch-ms or ISO timestamp carried by a
/// legacy row (on the task or its blocker). A future time point defers the
/// wait until it arrives; no fixed timeout or magic threshold is involved.
pub fn task_review_not_before_ms(task: &Value) -> Option<i64> {
    fn parse(value: &Value) -> Option<i64> {
        match value {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|v| v as i64)),
            Value::String(_) => crate::commitments::due_ms(value)
                .ok()
                .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok())),
            _ => None,
        }
    }
    let mut times = Vec::new();
    if let Some(due) = task.get("due").filter(|v| !v.is_null()) {
        if let Ok(ms) = crate::commitments::due_ms(due) {
            times.push(ms);
        }
    }
    let blocker = task.get("blocker").unwrap_or(&Value::Null);
    for container in [task, blocker] {
        for field in ["nextReviewAt", "reviewAfter"] {
            if let Some(ms) = container.get(field).and_then(parse) {
                times.push(ms);
            }
        }
    }
    times.into_iter().max()
}

/// True when a `pending` task declares an actionable external resource wait
/// (`needs_external_resource` without `unavailable: true`) whose check can be
/// probed autonomously (never an owner-only reply/decision) and whose next
/// review time point, if any, has arrived.
pub fn task_is_actionable_external_wait(task: &Value, now_ms: i64) -> bool {
    if task.get("status").and_then(Value::as_str) != Some("pending") {
        return false;
    }
    if task_review_not_before_ms(task).is_some_and(|at| at > now_ms) {
        return false;
    }
    task.get("blocker")
        .is_some_and(blocker_is_recheckable_external)
}

/// True when a `pending` task claims `needs_owner_decision` whose `questionId`
/// is missing or does NOT match any active live `openQuestions` entry.
pub fn task_is_dangling_decision(task: &Value, active_question_ids: &HashSet<String>) -> bool {
    if task.get("status").and_then(Value::as_str) != Some("pending") {
        return false;
    }
    let Some(blocker) = task.get("blocker").and_then(Value::as_object) else {
        return false;
    };
    if blocker.get("kind").and_then(Value::as_str) != Some("needs_owner_decision") {
        return false;
    }
    let qid = blocker
        .get("questionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    qid.is_empty() || !active_question_ids.contains(qid)
}

/// Structured wait classification for an open `pending` board row (or orphaned
/// `active_dispatch` row). Single source of truth shared across progress reads,
/// batched coordination summaries, Watchdog stall detection, and revive logic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PendingWaitKind {
    ReadyToDispatch,
    ActiveDispatch,
    OrphanedDispatch,
    Dependency,
    OwnerDecision,
    OwnerAction,
    DanglingDecision,
    ExternalResource,
    TerminalLimit,
    Unclassified,
}

impl PendingWaitKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadyToDispatch => "ready_to_dispatch",
            Self::ActiveDispatch => "active_dispatch",
            Self::OrphanedDispatch => "orphaned_dispatch",
            Self::Dependency => "dependency",
            Self::OwnerDecision => "owner_decision",
            Self::OwnerAction => "owner_action",
            Self::DanglingDecision => "dangling_decision",
            Self::ExternalResource => "external_resource",
            Self::TerminalLimit => "terminal_limit",
            Self::Unclassified => "unclassified",
        }
    }

    pub fn is_revivable(self) -> bool {
        matches!(
            self,
            Self::ReadyToDispatch
                | Self::DanglingDecision
                | Self::OrphanedDispatch
                | Self::ExternalResource
        )
    }
}

pub fn classify_pending_wait_kind(
    task: &Value,
    active_question_ids: Option<&HashSet<String>>,
    running_assignment_ids: Option<&HashSet<String>>,
    dependency_phases: Option<&HashMap<String, String>>,
    evidence_phase: Option<&str>,
) -> PendingWaitKind {
    let Some(blocker) = task.get("blocker").and_then(Value::as_object) else {
        return PendingWaitKind::Unclassified;
    };
    let kind = blocker.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "needs_external_resource" => {
            if blocker.get("unavailable") == Some(&Value::Bool(true))
                || evidence_phase == Some("limit")
            {
                PendingWaitKind::TerminalLimit
            } else if blocker_requires_owner_reply(blocker) {
                // External prerequisite requiring the owner's own step or
                // confirmation: never autonomously revivable by Watchdog, yet
                // distinct from a `needs_owner_decision` backed by a live
                // question card so the UI renders owner-action controls.
                PendingWaitKind::OwnerAction
            } else {
                PendingWaitKind::ExternalResource
            }
        }
        "needs_owner_decision" => {
            let qid = blocker
                .get("questionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if evidence_phase == Some("dangling_decision") || qid.is_empty() {
                PendingWaitKind::DanglingDecision
            } else if let Some(active_qs) = active_question_ids {
                if active_qs.contains(qid) {
                    PendingWaitKind::OwnerDecision
                } else {
                    PendingWaitKind::DanglingDecision
                }
            } else {
                PendingWaitKind::OwnerDecision
            }
        }
        "active_dispatch" => {
            let aid = blocker
                .get("assignmentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if aid.is_empty() || matches!(evidence_phase, Some("orphaned" | "ended" | "delivered"))
            {
                PendingWaitKind::OrphanedDispatch
            } else if let Some(running) = running_assignment_ids {
                if running.contains(aid) {
                    PendingWaitKind::ActiveDispatch
                } else {
                    PendingWaitKind::OrphanedDispatch
                }
            } else {
                PendingWaitKind::ActiveDispatch
            }
        }
        "blocked_by_dependency" => {
            let aid = blocker
                .get("assignmentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if aid.is_empty() || evidence_phase == Some("ready_to_dispatch") {
                return PendingWaitKind::ReadyToDispatch;
            }
            if let Some(dep_phases) = dependency_phases {
                if dep_phases
                    .get(aid)
                    .is_some_and(|p| is_dead_dependency_phase(p))
                {
                    return PendingWaitKind::ReadyToDispatch;
                }
            }
            PendingWaitKind::Dependency
        }
        "next_action" => {
            let action = blocker.get("action").and_then(Value::as_str).unwrap_or("");
            if evidence_phase == Some("idle") || generic_action(action) {
                PendingWaitKind::Unclassified
            } else {
                PendingWaitKind::ReadyToDispatch
            }
        }
        _ => PendingWaitKind::Unclassified,
    }
}

/// Structured read-time wait diagnostics matching `progressWaitDiagnostics`
/// in `contracts/project_coordination_v1.schema.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitDiagnostics {
    pub ready_to_dispatch: usize,
    pub owner_decision: usize,
    pub owner_action: usize,
    pub dangling_decision: usize,
    pub external_resource: usize,
    pub terminal_limit: usize,
    pub orphaned_dispatch: usize,
    pub unverified_in_progress: usize,
    pub dependency: usize,
    pub active_dispatch: usize,
    pub unclassified: usize,
}

impl WaitDiagnostics {
    pub fn actionable_revive_count(&self) -> usize {
        self.ready_to_dispatch
            + self.dangling_decision
            + self.orphaned_dispatch
            + self.external_resource
            + self.unverified_in_progress
    }

    pub fn to_json(&self) -> Value {
        json!({
            "readyToDispatch": self.ready_to_dispatch,
            "ownerDecision": self.owner_decision,
            "ownerAction": self.owner_action,
            "danglingDecision": self.dangling_decision,
            "externalResource": self.external_resource,
            "terminalLimit": self.terminal_limit,
            "orphanedDispatch": self.orphaned_dispatch,
            "unverifiedInProgress": self.unverified_in_progress,
            "dependency": self.dependency,
            "activeDispatch": self.active_dispatch,
            "unclassified": self.unclassified,
            "actionableReviveCount": self.actionable_revive_count(),
        })
    }
}

pub fn summarize_wait_diagnostics(
    tasks: &[Value],
    evidence_rows: Option<&[Value]>,
    active_question_ids: Option<&HashSet<String>>,
    running_assignment_ids: Option<&HashSet<String>>,
    dependency_phases: Option<&HashMap<String, String>>,
) -> WaitDiagnostics {
    let mut diag = WaitDiagnostics::default();
    for (idx, task) in tasks.iter().enumerate() {
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        let ev_phase = evidence_rows
            .and_then(|rows| rows.get(idx))
            .and_then(|row| row.get("phase"))
            .and_then(Value::as_str);
        if status == "in_progress" {
            let active_dispatch_blocker = task
                .get("blocker")
                .and_then(Value::as_object)
                .filter(|b| b.get("kind").and_then(Value::as_str) == Some("active_dispatch"));
            let orphaned_by_phase = matches!(ev_phase, Some("orphaned" | "ended" | "delivered"));
            let orphaned_by_live_set = !orphaned_by_phase
                && running_assignment_ids.is_some_and(|running| {
                    active_dispatch_blocker
                        .and_then(|b| b.get("assignmentId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|aid| aid.is_empty() || !running.contains(aid))
                });
            if orphaned_by_phase || orphaned_by_live_set {
                diag.orphaned_dispatch += 1;
            } else if ev_phase == Some("unverified")
                || (ev_phase.is_none()
                    && active_dispatch_blocker.is_none()
                    && running_assignment_ids.is_none_or(|running| running.is_empty()))
            {
                diag.unverified_in_progress += 1;
            }
            continue;
        }
        if status != "pending" {
            continue;
        }
        match classify_pending_wait_kind(
            task,
            active_question_ids,
            running_assignment_ids,
            dependency_phases,
            ev_phase,
        ) {
            PendingWaitKind::ReadyToDispatch => diag.ready_to_dispatch += 1,
            PendingWaitKind::ActiveDispatch => diag.active_dispatch += 1,
            PendingWaitKind::OrphanedDispatch => diag.orphaned_dispatch += 1,
            PendingWaitKind::Dependency => diag.dependency += 1,
            PendingWaitKind::OwnerDecision => diag.owner_decision += 1,
            PendingWaitKind::OwnerAction => diag.owner_action += 1,
            PendingWaitKind::DanglingDecision => diag.dangling_decision += 1,
            PendingWaitKind::ExternalResource => diag.external_resource += 1,
            PendingWaitKind::TerminalLimit => diag.terminal_limit += 1,
            PendingWaitKind::Unclassified => diag.unclassified += 1,
        }
    }
    diag
}

/// Read-time board revival assessment used by Coordinator settlement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardRevivalAssessment {
    pub ready_to_dispatch: usize,
    pub orphaned_dispatch: usize,
    pub dangling_decision: usize,
    pub recheckable_external_wait: usize,
    pub unverified_in_progress: usize,
    pub ready_task_keys: Vec<String>,
    pub orphaned_task_keys: Vec<String>,
    pub dangling_decision_task_keys: Vec<String>,
    pub recheckable_external_wait_task_keys: Vec<String>,
    pub unverified_in_progress_task_keys: Vec<String>,
    /// Canonical hash of the actionable rows' facts (task key, category,
    /// blocker, time point) so settlement revival can dedupe across board
    /// revisions when prose or revision changed but the actionable facts did
    /// not (no repeat wake without new information or an arrived time point).
    pub fact_signature: String,
}

impl BoardRevivalAssessment {
    pub fn actionable_count(&self) -> usize {
        self.ready_to_dispatch
            + self.orphaned_dispatch
            + self.dangling_decision
            + self.recheckable_external_wait
            + self.unverified_in_progress
    }

    pub fn needs_revival(&self) -> bool {
        self.actionable_count() > 0
    }

    pub fn to_json(&self) -> Value {
        json!({
            "needsRevival": self.needs_revival(),
            "actionable": self.actionable_count(),
            "readyToDispatch": self.ready_to_dispatch,
            "orphanedDispatch": self.orphaned_dispatch,
            "danglingDecision": self.dangling_decision,
            "recheckableExternalWait": self.recheckable_external_wait,
            "unverifiedInProgress": self.unverified_in_progress,
            "factSignature": self.fact_signature,
            "readyTaskKeys": self.ready_task_keys,
            "orphanedTaskKeys": self.orphaned_task_keys,
            "danglingDecisionTaskKeys": self.dangling_decision_task_keys,
            "recheckableExternalWaitTaskKeys": self.recheckable_external_wait_task_keys,
            "unverifiedInProgressTaskKeys": self.unverified_in_progress_task_keys,
        })
    }
}

/// Build the `progressEvidence` rows for one board snapshot. Pure helper shared
/// by settlement revival and tests; output order matches `board.tasks`.
pub fn build_board_evidence_rows(
    board: &Value,
    task_keys: &[String],
    live_assignment_ids: &HashSet<String>,
    active_question_ids: &HashSet<String>,
) -> Vec<Value> {
    build_board_evidence_rows_with_dependencies(
        board,
        task_keys,
        live_assignment_ids,
        active_question_ids,
        None,
    )
}

/// Build the `progressEvidence` rows for one board snapshot with optional
/// upstream dependency phases so `blocked_by_dependency` rows whose upstream
/// assignment has already reached a terminal/dead phase promote directly to
/// `ready_to_dispatch`.
pub fn build_board_evidence_rows_with_dependencies(
    board: &Value,
    task_keys: &[String],
    live_assignment_ids: &HashSet<String>,
    active_question_ids: &HashSet<String>,
    dependency_phases: Option<&HashMap<String, String>>,
) -> Vec<Value> {
    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut rows = Vec::with_capacity(tasks.len());
    for (idx, task) in tasks.iter().enumerate() {
        let status = task
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending");
        let mut row = Map::new();
        row.insert(
            "taskKey".to_owned(),
            Value::String(task_keys.get(idx).cloned().unwrap_or_default()),
        );
        row.insert("status".to_owned(), Value::String(status.to_owned()));
        if status == "pending" {
            let wk = classify_pending_wait_kind(
                task,
                Some(active_question_ids),
                Some(live_assignment_ids),
                dependency_phases,
                None,
            );
            let (phase, live, failure_reason) = match wk {
                PendingWaitKind::ReadyToDispatch => ("ready_to_dispatch", false, None),
                PendingWaitKind::ActiveDispatch => ("active", true, None),
                PendingWaitKind::OrphanedDispatch => ("orphaned", false, Some("no_live_worker")),
                PendingWaitKind::DanglingDecision => (
                    "dangling_decision",
                    false,
                    Some("question_not_found_or_resolved"),
                ),
                PendingWaitKind::TerminalLimit => ("limit", false, None),
                PendingWaitKind::OwnerDecision
                | PendingWaitKind::OwnerAction
                | PendingWaitKind::ExternalResource
                | PendingWaitKind::Dependency => ("waiting", false, None),
                PendingWaitKind::Unclassified => ("idle", false, None),
            };
            row.insert("phase".to_owned(), Value::String(phase.to_owned()));
            row.insert("waitKind".to_owned(), Value::String(wk.as_str().to_owned()));
            row.insert("live".to_owned(), Value::Bool(live));
            if let Some(reason) = failure_reason {
                row.insert("failureReason".to_owned(), Value::String(reason.to_owned()));
            }
            if let Some(blocker) = task.get("blocker").and_then(Value::as_object) {
                match blocker.get("kind").and_then(Value::as_str) {
                    Some("needs_owner_decision") => {
                        if let Some(qid) = blocker
                            .get("questionId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            row.insert("questionId".to_owned(), Value::String(qid.to_owned()));
                        }
                    }
                    Some("active_dispatch") => {
                        if let Some(aid) = blocker
                            .get("assignmentId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            row.insert("assignmentId".to_owned(), Value::String(aid.to_owned()));
                        }
                    }
                    _ => {}
                }
            }
        } else if status == "in_progress" {
            let blocker = task.get("blocker").and_then(Value::as_object);
            let active_aid = blocker
                .filter(|b| b.get("kind").and_then(Value::as_str) == Some("active_dispatch"))
                .and_then(|b| b.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(aid) = active_aid {
                row.insert("assignmentId".to_owned(), Value::String(aid.to_owned()));
                if live_assignment_ids.contains(aid) {
                    row.insert("phase".to_owned(), Value::String("active".to_owned()));
                    row.insert("live".to_owned(), Value::Bool(true));
                } else {
                    row.insert("phase".to_owned(), Value::String("orphaned".to_owned()));
                    row.insert(
                        "waitKind".to_owned(),
                        Value::String("orphaned_dispatch".to_owned()),
                    );
                    row.insert("live".to_owned(), Value::Bool(false));
                    row.insert(
                        "failureReason".to_owned(),
                        Value::String("no_live_worker".to_owned()),
                    );
                }
            } else {
                let phase = crate::continuation::phase_for_unlinked_with_questions(
                    task,
                    Some(active_question_ids),
                );
                row.insert("phase".to_owned(), Value::String(phase.to_owned()));
                row.insert("live".to_owned(), Value::Bool(false));
                if phase == "dangling_decision" {
                    row.insert(
                        "failureReason".to_owned(),
                        Value::String("question_not_found_or_resolved".to_owned()),
                    );
                }
            }
        } else {
            row.insert("phase".to_owned(), Value::String(status.to_owned()));
            row.insert("live".to_owned(), Value::Bool(false));
        }
        rows.push(Value::Object(row));
    }
    rows
}

fn push_assessment_key(bucket: &mut Vec<String>, key: &str) {
    if !key.is_empty() && !bucket.iter().any(|existing| existing == key) {
        bucket.push(key.to_owned());
    }
}

fn push_revival_fact(
    facts: &mut Vec<Value>,
    key: &str,
    category: &str,
    task: &Value,
    evidence_row: Option<&Value>,
) {
    facts.push(json!({
        "taskKey": key,
        "category": category,
        "blocker": task.get("blocker").cloned().unwrap_or(Value::Null),
        "due": task.get("due").cloned().unwrap_or(Value::Null),
        "nextReviewAt": task
            .get("nextReviewAt")
            .or_else(|| task.pointer("/blocker/nextReviewAt"))
            .cloned()
            .unwrap_or(Value::Null),
        "reviewAfter": task
            .get("reviewAfter")
            .or_else(|| task.pointer("/blocker/reviewAfter"))
            .cloned()
            .unwrap_or(Value::Null),
        "assignmentId": evidence_row
            .and_then(|row| row.get("assignmentId"))
            .cloned()
            .unwrap_or(Value::Null),
    }));
}

/// Pure board revival classifier shared by both settlement owners.
pub fn board_revival_assessment(
    board: &Value,
    live_assignments: &HashSet<String>,
    evidence_rows: &[Value],
    now_ms: i64,
) -> BoardRevivalAssessment {
    let mut out = BoardRevivalAssessment::default();
    if !live_assignments.is_empty() {
        return out;
    }
    let Some(tasks) = board.get("tasks").and_then(Value::as_array) else {
        return out;
    };
    let mut facts: Vec<Value> = Vec::new();
    for (idx, task) in tasks.iter().enumerate() {
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "pending" | "in_progress") {
            continue;
        }
        let ev = evidence_rows.get(idx).filter(|row| {
            row.get("status")
                .and_then(Value::as_str)
                .is_none_or(|s| s == status)
        });
        let key = ev
            .and_then(|row| row.get("taskKey"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let phase = ev.and_then(|row| row.get("phase")).and_then(Value::as_str);
        let wait_kind = ev
            .and_then(|row| row.get("waitKind"))
            .and_then(Value::as_str);
        // A future contract time point (`due`, or a legacy `nextReviewAt` /
        // `reviewAfter`) defers an external wait until the time point arrives;
        // a new time point changes the fact signature and re-enables revival.
        let review_deferred = task_review_not_before_ms(task).is_some_and(|at| at > now_ms);
        if status == "in_progress" {
            let blocker = task.get("blocker").and_then(Value::as_object);
            let active_aid = blocker
                .filter(|b| b.get("kind").and_then(Value::as_str) == Some("active_dispatch"))
                .and_then(|b| b.get("assignmentId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let orphaned_active = active_aid.is_some_and(|aid| !live_assignments.contains(aid));
            let derived_phase = phase.unwrap_or_else(|| {
                if orphaned_active {
                    "orphaned"
                } else if active_aid.is_some() {
                    "active"
                } else {
                    crate::continuation::phase_for_unlinked(task)
                }
            });
            if derived_phase == "unverified" {
                out.unverified_in_progress += 1;
                push_assessment_key(&mut out.unverified_in_progress_task_keys, key);
                push_revival_fact(&mut facts, key, "unverified_in_progress", task, ev);
            } else if matches!(derived_phase, "orphaned" | "ended" | "delivered")
                || wait_kind == Some("orphaned_dispatch")
            {
                out.orphaned_dispatch += 1;
                push_assessment_key(&mut out.orphaned_task_keys, key);
                push_revival_fact(&mut facts, key, "orphaned_dispatch", task, ev);
            } else if derived_phase == "ready_to_dispatch" {
                out.ready_to_dispatch += 1;
                push_assessment_key(&mut out.ready_task_keys, key);
                push_revival_fact(&mut facts, key, "ready_to_dispatch", task, ev);
            }
            continue;
        }
        let category = if let Some(kind) = wait_kind {
            match kind {
                "ready_to_dispatch" => Some("ready"),
                "orphaned_dispatch" => Some("orphaned"),
                "dangling_decision" => Some("dangling"),
                "external_resource" if !review_deferred => Some("external"),
                _ => None,
            }
        } else if let Some(phase) = phase {
            match phase {
                "ready_to_dispatch" => Some("ready"),
                "orphaned" => Some("orphaned"),
                "dangling_decision" => Some("dangling"),
                _ => None,
            }
        } else {
            let blocker = task.get("blocker").and_then(Value::as_object);
            match blocker
                .and_then(|b| b.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("")
            {
                "active_dispatch" => Some("orphaned"),
                "needs_external_resource"
                    if !review_deferred && task_is_actionable_external_wait(task, now_ms) =>
                {
                    Some("external")
                }
                // Only an unanswered decision whose questionId is missing is
                // dangling; a live pending owner decision is not actionable.
                "needs_owner_decision" => {
                    let qid = blocker
                        .and_then(|b| b.get("questionId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if qid.is_empty() {
                        Some("dangling")
                    } else {
                        None
                    }
                }
                "next_action" => Some("ready"),
                _ => None,
            }
        };
        match category {
            Some("ready") => {
                out.ready_to_dispatch += 1;
                push_assessment_key(&mut out.ready_task_keys, key);
                push_revival_fact(&mut facts, key, "ready_to_dispatch", task, ev);
            }
            Some("orphaned") => {
                out.orphaned_dispatch += 1;
                push_assessment_key(&mut out.orphaned_task_keys, key);
                push_revival_fact(&mut facts, key, "orphaned_dispatch", task, ev);
            }
            Some("dangling") => {
                out.dangling_decision += 1;
                push_assessment_key(&mut out.dangling_decision_task_keys, key);
                push_revival_fact(&mut facts, key, "dangling_decision", task, ev);
            }
            Some("external") => {
                out.recheckable_external_wait += 1;
                push_assessment_key(&mut out.recheckable_external_wait_task_keys, key);
                push_revival_fact(&mut facts, key, "recheckable_external_wait", task, ev);
            }
            _ => {}
        }
    }
    let canonical = crate::text::py_json_dumps(&Value::Array(facts), true, true, false);
    out.fact_signature = sha256_hex(canonical.as_bytes());
    out
}

/// Predicate form of [`board_revival_assessment`]: true when no live
/// assignment exists and the board has at least one actionable row.
pub fn board_needs_revival(
    board: &Value,
    live_assignments: &HashSet<String>,
    evidence_rows: &[Value],
    now_ms: i64,
) -> bool {
    board_revival_assessment(board, live_assignments, evidence_rows, now_ms).needs_revival()
}

pub fn task_is_idle(
    task: &Value,
    running_assignment_ids: &HashSet<String>,
    dependency_phases: &HashMap<String, String>,
) -> bool {
    if task.get("status").and_then(Value::as_str) != Some("pending") {
        return false;
    }
    let Some(blocker) = task.get("blocker").filter(|v| is_truthy(v)) else {
        return true;
    };
    let kind = blocker.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "active_dispatch" => {
            let aid = blocker
                .get("assignmentId")
                .and_then(Value::as_str)
                .unwrap_or("");
            !running_assignment_ids.contains(aid)
        }
        "blocked_by_dependency" => {
            let aid = blocker
                .get("assignmentId")
                .and_then(Value::as_str)
                .unwrap_or("");
            dependency_phases
                .get(aid)
                .is_some_and(|p| DEAD_DEPENDENCY_PHASES.contains(&p.as_str()))
        }
        "next_action" => {
            let action = blocker.get("action").and_then(Value::as_str).unwrap_or("");
            generic_action(action)
        }
        _ => false,
    }
}

pub fn idle_task_keys(
    tasks: &[Value],
    keys: &[String],
    running_assignment_ids: &HashSet<String>,
    dependency_phases: &HashMap<String, String>,
) -> Vec<String> {
    tasks
        .iter()
        .zip(keys.iter())
        .filter(|(t, _)| task_is_idle(t, running_assignment_ids, dependency_phases))
        .map(|(_, k)| k.clone())
        .collect()
}

/// Do not publish conflicting positive phases for one assignment in one read.
pub fn reconcile_work_phases(work: &mut Value, projected_rows: Option<&mut Vec<Value>>) -> bool {
    let Some(proj_rows) = projected_rows else {
        return false;
    };
    let mut phases: HashMap<String, String> = HashMap::new();
    let mut collect_work = |group: &Value| {
        if let Some(rows) = group.get("rows").and_then(Value::as_array) {
            for row in rows {
                if let (Some(aid), Some(phase)) = (
                    row.get("assignmentId").and_then(Value::as_str),
                    row.get("phase").and_then(Value::as_str),
                ) {
                    phases.insert(aid.to_owned(), phase.to_owned());
                }
            }
        }
    };
    collect_work(work);
    if let Some(additional) = work.get("additionalRequests").and_then(Value::as_array) {
        for g in additional {
            collect_work(g);
        }
    }
    let mut conflicts: HashSet<String> = HashSet::new();
    for row in proj_rows.iter() {
        let Some(aid) = row.get("assignmentId").and_then(Value::as_str) else {
            continue;
        };
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        let phase = row.get("phase").and_then(Value::as_str).unwrap_or("");
        if let Some(wp) = phases.get(aid) {
            if OPEN_TASK_STATUSES.contains(&status)
                && phase != "unknown"
                && wp != "unknown"
                && phase != wp
            {
                conflicts.insert(aid.to_owned());
            }
        }
    }
    if conflicts.is_empty() {
        return false;
    }
    let clear_group = |group: &mut Value| {
        if let Some(rows) = group.get_mut("rows").and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(obj) = row.as_object_mut() {
                    if obj
                        .get("assignmentId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| conflicts.contains(id))
                    {
                        obj.insert("phase".to_owned(), Value::String("unknown".to_owned()));
                    }
                }
            }
        }
    };
    clear_group(work);
    if let Some(additional) = work
        .get_mut("additionalRequests")
        .and_then(Value::as_array_mut)
    {
        for g in additional {
            clear_group(g);
        }
    }
    for row in proj_rows.iter_mut() {
        if let Some(obj) = row.as_object_mut() {
            let aid_conflict = obj
                .get("assignmentId")
                .and_then(Value::as_str)
                .is_some_and(|id| conflicts.contains(id));
            let is_open = obj
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| OPEN_TASK_STATUSES.contains(&s));
            if aid_conflict && is_open {
                obj.insert("phase".to_owned(), Value::String("unknown".to_owned()));
                obj.remove("conversationId");
                obj.remove("lastEvidenceAt");
            }
        }
    }
    true
}

pub fn idle_evidence_inputs(
    head: &Value,
    work: &Value,
    projected_rows: Option<&[Value]>,
) -> (Vec<String>, HashMap<String, String>) {
    let mut phases: HashMap<String, Vec<String>> = HashMap::new();
    let mut add_row = |row: &Value| {
        if let (Some(aid), Some(phase)) = (
            row.get("assignmentId").and_then(Value::as_str),
            row.get("phase").and_then(Value::as_str),
        ) {
            let entry = phases.entry(aid.to_owned()).or_default();
            if !entry.iter().any(|p| p == phase) {
                entry.push(phase.to_owned());
            }
        }
    };
    if let Some(rows) = work.get("rows").and_then(Value::as_array) {
        for r in rows {
            add_row(r);
        }
    }
    if let Some(additional) = work.get("additionalRequests").and_then(Value::as_array) {
        for g in additional {
            if let Some(rows) = g.get("rows").and_then(Value::as_array) {
                for r in rows {
                    add_row(r);
                }
            }
        }
    }
    if let Some(prows) = projected_rows {
        for r in prows {
            if r.get("assignmentId").is_some_and(is_truthy) {
                add_row(r);
            }
        }
    }
    let mut blockers: HashSet<String> = HashSet::new();
    if let Some(tasks) = head
        .get("board")
        .and_then(|b| b.get("tasks"))
        .and_then(Value::as_array)
    {
        for task in tasks {
            if let Some(b) = task.get("blocker").and_then(Value::as_object) {
                if b.get("kind").and_then(Value::as_str) == Some("active_dispatch") {
                    if let Some(aid) = b.get("assignmentId").and_then(Value::as_str) {
                        blockers.insert(aid.to_owned());
                    }
                }
            }
        }
    }
    let running: Vec<String> = blockers
        .into_iter()
        .filter(|id| match phases.get(id) {
            None => true,
            Some(vals) => !vals
                .iter()
                .all(|p| DEAD_DEPENDENCY_PHASES.contains(&p.as_str())),
        })
        .collect();
    let settled: HashMap<String, String> = phases
        .into_iter()
        .filter(|(_, vals)| {
            !vals.is_empty()
                && vals
                    .iter()
                    .all(|p| DEAD_DEPENDENCY_PHASES.contains(&p.as_str()))
        })
        .map(|(k, vals)| (k, vals[0].clone()))
        .collect();
    (running, settled)
}

/// Find up to 3 closest existing board titles to `needle` for actionable
/// mismatch recovery when a `changes[]` or `remove_titles` item does not match
/// an exact title. Uses deterministic token + substring overlap (zero tuning
/// hyperparameters).
pub fn closest_board_titles(tasks: &[Value], needle: &str) -> Vec<String> {
    let needle_norm = collapse_ws(needle).to_lowercase();
    if needle_norm.is_empty() {
        return Vec::new();
    }
    let needle_tokens: HashSet<&str> = needle_norm
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.chars().count() >= 2)
        .collect();
    let needle_chars: HashSet<char> = needle_norm.chars().filter(|c| !c.is_whitespace()).collect();
    let mut scored: Vec<(usize, usize, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for task in tasks {
        let Some(title) = task.get("title").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(title.to_owned()) {
            continue;
        }
        let cand_norm = collapse_ws(title).to_lowercase();
        let mut score = 0usize;
        if cand_norm.contains(&needle_norm) || needle_norm.contains(&cand_norm) {
            score += 100;
        }
        let cand_tokens: HashSet<&str> = cand_norm
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| s.chars().count() >= 2)
            .collect();
        let shared_tokens = needle_tokens.intersection(&cand_tokens).count();
        score += shared_tokens * 20;
        if shared_tokens == 0 && score == 0 {
            let cand_chars: HashSet<char> =
                cand_norm.chars().filter(|c| !c.is_whitespace()).collect();
            let shared_chars = needle_chars.intersection(&cand_chars).count();
            // Require meaningful multi-character overlap (e.g., CJK or typo titles)
            // so unrelated short strings like "T1" vs "BrandNew" return no false hit.
            if shared_chars >= 3 && shared_chars * 2 >= needle_chars.len().min(cand_chars.len()) {
                score += shared_chars;
            }
        }
        if score > 0 {
            let len_diff = cand_norm
                .chars()
                .count()
                .abs_diff(needle_norm.chars().count());
            scored.push((score, len_diff, title.to_owned()));
        }
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.into_iter().take(3).map(|(_, _, t)| t).collect()
}

/// Whether text explicitly records that no completion verification was needed.
///
/// Accepted forms are `verified-free: <reason>` (the documented form) or
/// `verified-free <reason>`, case-insensitively, with a non-empty reason.
pub fn is_explicit_verified_free(text: &str) -> bool {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("verified-free") else {
        return false;
    };
    let rest = rest.trim();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
    !rest.is_empty()
}

/// Whether a task row carries valid completion evidence.
///
/// A completed row is verified when it carries a non-blank single-line
/// `evidence` value (changed files, commit SHA, verification/test result) or
/// an explicit verified-free reason in `reason`.
pub fn task_completion_evidence_valid(task: &Value) -> bool {
    if let Some(evidence) = task.get("evidence").and_then(Value::as_str) {
        let trimmed = evidence.trim();
        if !trimmed.is_empty() && !trimmed.contains(['\r', '\n']) {
            return true;
        }
    }
    task.get("reason")
        .and_then(Value::as_str)
        .is_some_and(is_explicit_verified_free)
}

/// Refuse any completed row that neither carries completion evidence nor is a
/// legacy completed row carried from `previous` without evidence.
fn validate_completion_evidence(previous: &Value, next: &[Value]) -> Result<(), RpcError> {
    let mut legacy_completed: HashMap<String, usize> = HashMap::new();
    if let Some(prev_tasks) = previous.get("tasks").and_then(Value::as_array) {
        for task in prev_tasks {
            if task.get("status").and_then(Value::as_str) == Some("completed")
                && !task_completion_evidence_valid(task)
            {
                if let Some(title) = task.get("title").and_then(Value::as_str) {
                    *legacy_completed.entry(title.to_owned()).or_insert(0) += 1;
                }
            }
        }
    }
    for task in next {
        if task.get("status").and_then(Value::as_str) != Some("completed")
            || task_completion_evidence_valid(task)
        {
            continue;
        }
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        if let Some(remaining) = legacy_completed.get_mut(title) {
            if *remaining > 0 {
                *remaining -= 1;
                continue;
            }
        }
        return Err(crate::error::value(format!(
            "task {} cannot be marked completed without evidence: add evidence with changed files, commit SHA, or verification/test result, or state an explicit verified-free reason (`verified-free: <reason>`)",
            py_repr_str(title)
        )));
    }
    Ok(())
}

/// Refuse any newly written or status-changed `cancelled` row without a
/// non-empty `reason`; a legacy cancelled row carried from `previous` without
/// a reason stays allowed so existing history is never rewritten.
fn validate_cancelled_reasons(previous: &Value, next: &[Value]) -> Result<(), RpcError> {
    let mut legacy_cancelled: HashMap<String, usize> = HashMap::new();
    if let Some(prev_tasks) = previous.get("tasks").and_then(Value::as_array) {
        for task in prev_tasks {
            if task.get("status").and_then(Value::as_str) == Some("cancelled")
                && !filled(task.get("reason"))
            {
                if let Some(title) = task.get("title").and_then(Value::as_str) {
                    *legacy_cancelled.entry(title.to_owned()).or_insert(0) += 1;
                }
            }
        }
    }
    for task in next {
        if task.get("status").and_then(Value::as_str) != Some("cancelled")
            || filled(task.get("reason"))
        {
            continue;
        }
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        if let Some(remaining) = legacy_cancelled.get_mut(title) {
            if *remaining > 0 {
                *remaining -= 1;
                continue;
            }
        }
        return Err(crate::error::value(format!(
            "task {} cannot be cancelled without a non-empty reason: add reason stating why it stopped",
            py_repr_str(title)
        )));
    }
    Ok(())
}

/// Whether two board rows carry identical fields except for `title`.
pub(crate) fn same_task_except_title(a: &Value, b: &Value) -> bool {
    let (Some(ao), Some(bo)) = (a.as_object(), b.as_object()) else {
        return false;
    };
    let a_keys: HashSet<&str> = ao
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "title")
        .collect();
    let b_keys: HashSet<&str> = bo
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "title")
        .collect();
    a_keys == b_keys && a_keys.iter().all(|key| ao.get(*key) == bo.get(*key))
}

/// Refuse any board update that drops a `pending` or `in_progress` row that was
/// on `previous`. The terminal state (completed with evidence / verified-free,
/// or cancelled with a reason) must be committed on a board first so
/// task_history sees the departure from a terminal row instead of recording an
/// unexplained `dropped` open row.
///
/// A complete replacement may rename an open row by giving it a distinct new
/// title while keeping its non-title fields unchanged; that successor accounts
/// for one unmatched open row. Dropping an open row without such a successor
/// still fails closed, including duplicate-title edits. Close the renamed row
/// with `changes` in a later update.
fn validate_open_rows_retained(
    previous: &Value,
    next: &[Value],
    replacement: bool,
    in_place_conversions: &[Value],
) -> Result<(), RpcError> {
    let Some(prev_tasks) = previous.get("tasks").and_then(Value::as_array) else {
        return Ok(());
    };
    let is_open = |task: &Value| {
        OPEN_TASK_STATUSES.contains(&task.get("status").and_then(Value::as_str).unwrap_or(""))
    };
    let mut prev_by_title: HashMap<String, Vec<&Value>> = HashMap::new();
    for task in prev_tasks {
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        prev_by_title
            .entry(title.to_owned())
            .or_default()
            .push(task);
    }
    let mut next_by_title: HashMap<String, Vec<&Value>> = HashMap::new();
    for task in next {
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        next_by_title
            .entry(title.to_owned())
            .or_default()
            .push(task);
    }
    // Rows whose title did not exist on `previous` are the explicit rename /
    // rename-and-close successors a complete replacement may use.
    let new_title_rows: Vec<&Value> = next
        .iter()
        .filter(|row| {
            let title = row.get("title").and_then(Value::as_str).unwrap_or("");
            !prev_by_title.contains_key(title)
        })
        .collect();
    let mut used_new = vec![false; new_title_rows.len()];
    let mut deficits: Vec<(String, Vec<&Value>, usize, bool)> = Vec::new();
    let mut offenders: Vec<String> = Vec::new();
    let mut ambiguous: Vec<String> = Vec::new();
    for (title, prev_rows) in &prev_by_title {
        if !prev_rows.iter().any(|row| is_open(row)) {
            continue;
        }
        let next_rows: &[&Value] = next_by_title.get(title).map(Vec::as_slice).unwrap_or(&[]);
        let mut prev_unmatched = vec![true; prev_rows.len()];
        let mut next_unmatched = vec![true; next_rows.len()];
        // Reserve unchanged rows first (same matching order as task_history) so
        // removing a terminal namesake never forces the surviving open row out.
        for (ni, next_row) in next_rows.iter().enumerate() {
            if let Some(pi) =
                (0..prev_rows.len()).find(|&pi| prev_unmatched[pi] && prev_rows[pi] == *next_row)
            {
                prev_unmatched[pi] = false;
                next_unmatched[ni] = false;
            }
        }
        let unmatched_open_rows: Vec<&Value> = prev_rows
            .iter()
            .enumerate()
            .filter(|(pi, row)| prev_unmatched[*pi] && is_open(row))
            .map(|(_, row)| *row)
            .collect();
        let unmatched_open = unmatched_open_rows.len();
        if prev_rows.len() > 1 {
            // Same-title rows cannot be identified by title alone: an edited
            // namesake could silently absorb the open row's key. Only in-place
            // conversions still present in `next` (same value, with
            // multiplicity) may match an unmatched open occurrence; fail closed
            // otherwise, including converted rows later removed by remove_titles.
            let mut surviving_converted = 0usize;
            for converted in in_place_conversions
                .iter()
                .filter(|row| row.get("title").and_then(Value::as_str) == Some(title.as_str()))
            {
                if let Some(ni) = (0..next_rows.len())
                    .find(|&ni| next_unmatched[ni] && next_rows[ni] == converted)
                {
                    next_unmatched[ni] = false;
                    surviving_converted += 1;
                }
            }
            let deficit = unmatched_open.saturating_sub(surviving_converted);
            if deficit > 0 {
                deficits.push((title.clone(), unmatched_open_rows, deficit, true));
            }
            continue;
        }
        let remaining_next = next_unmatched.iter().filter(|&&kept| kept).count();
        let deficit = unmatched_open.saturating_sub(remaining_next);
        if deficit > 0 {
            deficits.push((title.clone(), unmatched_open_rows, deficit, false));
        }
    }
    // Account each open-row deficit with an explicit rename successor: an open
    // row with identical non-title fields under a new title. Closing a renamed
    // row is a separate `changes` update by its new exact title. The candidate
    // group must match one-to-one with the needed open rows with no ties, the
    // same uniqueness rule `plan_transition_match_existing` uses; otherwise
    // fail closed instead of letting task_history drop the old key.
    for (title, open_rows, deficit, duplicate) in deficits {
        let candidates: Vec<usize> = new_title_rows
            .iter()
            .enumerate()
            .filter(|(idx, candidate)| {
                !used_new[*idx]
                    && is_open(candidate)
                    && open_rows
                        .iter()
                        .any(|prev| same_task_except_title(prev, candidate))
            })
            .map(|(idx, _)| idx)
            .collect();
        let mut matched = replacement && candidates.len() == deficit && deficit > 0;
        if matched {
            let mut available_old = vec![true; open_rows.len()];
            for &ci in &candidates {
                let candidate = new_title_rows[ci];
                if let Some(oi) = (0..open_rows.len()).find(|&oi| {
                    available_old[oi] && same_task_except_title(open_rows[oi], candidate)
                }) {
                    available_old[oi] = false;
                } else {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            for ci in candidates {
                used_new[ci] = true;
            }
        } else if duplicate || !candidates.is_empty() {
            ambiguous.push(title);
        } else {
            offenders.push(title);
        }
    }
    if !ambiguous.is_empty() {
        ambiguous.sort();
        let listed = ambiguous
            .iter()
            .map(|title| py_repr_str(title))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(crate::error::value(format!(
            "ambiguous open-row task update(s) {listed}: an update cannot tell which same-title or renamed row is being edited, so an open row could be lost; keep the open row unchanged and give each duplicate a distinct title in a complete replacement (a renamed open row keeps its fields and has exactly one matching new title; list the old title in remove_titles), then edit or close it by exact title; terminal rows need completed with evidence (or `verified-free: <reason>`) or cancelled with a non-empty reason before prune or remove"
        )));
    }
    if offenders.is_empty() {
        return Ok(());
    }
    offenders.sort();
    let listed = offenders
        .iter()
        .map(|title| py_repr_str(title))
        .collect::<Vec<_>>()
        .join(", ");
    let prefix = if replacement {
        "complete replacement cannot omit open task(s)"
    } else {
        "update cannot remove open task(s)"
    };
    Err(crate::error::value(format!(
        "{prefix} {listed} from the board: a pending/in_progress task must first be written completed with evidence (or `verified-free: <reason>`) or cancelled with a non-empty reason, then pruned or removed in the next update; or rename it in a complete replacement keeping its fields (new title, old title listed in remove_titles), then close it by exact title"
    )))
}

/// Summary of rows pruned or removed during a patch-mode `update_task_progress` call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardPatchSummary {
    pub removed_titles: Vec<String>,
    pub pruned_terminal: usize,
    pub removed_explicit: usize,
    pub cancelled_orphaned: usize,
    pub cancelled_limits: usize,
}

/// Validate `coordinator_progress::board_from_update`.
pub fn board_from_update(previous: &Value, arguments: &Value) -> Result<Value, RpcError> {
    board_from_update_with_orphans(previous, arguments, None).map(|(board, _)| board)
}

/// Apply `update_task_progress` arguments against `previous`, optionally pruning
/// open `active_dispatch` rows whose `assignmentId` is in `orphaned_assignment_ids`
/// (verified missing or terminal against authoritative live worker state).
pub fn board_from_update_with_orphans(
    previous: &Value,
    arguments: &Value,
    orphaned_assignment_ids: Option<&HashSet<String>>,
) -> Result<(Value, BoardPatchSummary), RpcError> {
    let args = arguments
        .as_object()
        .ok_or_else(|| crate::error::value("arguments must be an object"))?;
    if let Some(tasks) = args.get("tasks") {
        let summary = args
            .get("summary")
            .cloned()
            .ok_or_else(|| crate::error::value("summary is required"))?;
        let task_rows = tasks
            .as_array()
            .ok_or_else(|| crate::error::value("tasks must be an array"))?;
        validate_completion_evidence(previous, task_rows)?;
        validate_cancelled_reasons(previous, task_rows)?;
        validate_open_rows_retained(previous, task_rows, true, &[])?;
        return Ok((
            json!({"summary": summary, "tasks": tasks}),
            BoardPatchSummary::default(),
        ));
    }
    if previous.is_null() && !args.contains_key("summary") {
        return Err(crate::error::value(
            "summary is required to create the first task board",
        ));
    }
    let mut tasks: Vec<Value> = previous
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut positions: HashMap<String, Option<usize>> = HashMap::new();
    for (idx, task) in tasks.iter().enumerate() {
        let title = task
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match positions.entry(title) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.insert(None);
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(Some(idx));
            }
        }
    }
    if let Some(changes_val) = args.get("changes") {
        let changes = changes_val
            .as_array()
            .ok_or_else(|| crate::error::value("changes must be an array"))?;
        let mut seen: HashSet<String> = HashSet::new();
        for change in changes {
            let ch = change
                .as_object()
                .ok_or_else(|| crate::error::value("change must be an object"))?;
            let title = ch
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| crate::error::value("change title is required"))?;
            if !seen.insert(title.to_owned()) {
                return Err(crate::error::value(format!(
                    "specify one change per title: {}",
                    py_repr_str(title)
                )));
            }
            match positions.get(title) {
                None => {
                    if !ch.contains_key("status") {
                        let closest = closest_board_titles(&tasks, title);
                        let hint = if closest.is_empty() {
                            String::new()
                        } else {
                            let listed = closest
                                .iter()
                                .map(|t| py_repr_str(t))
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!("; closest existing titles: {listed}")
                        };
                        return Err(crate::error::value(format!(
                            "new task {} needs status; to edit a task, use its exact title{hint}",
                            py_repr_str(title)
                        )));
                    }
                    let mut new_task = Map::new();
                    for (k, v) in ch {
                        if (k != "reason" && k != "blocker" && k != "evidence") || !v.is_null() {
                            new_task.insert(k.clone(), v.clone());
                        }
                    }
                    tasks.push(Value::Object(new_task));
                }
                Some(None) => {
                    return Err(crate::error::value(format!(
                        "title {} is ambiguous; distinguish the tasks with a complete replacement that gives each duplicate a distinct title (list the old title in remove_titles), then edit by exact title",
                        py_repr_str(title)
                    )));
                }
                Some(Some(idx)) => {
                    let old = tasks[*idx].as_object().cloned().unwrap_or_default();
                    let mut updated = old.clone();
                    for (k, v) in ch {
                        updated.insert(k.clone(), v.clone());
                    }
                    let status_changed = updated.get("status") != old.get("status");
                    if updated.get("reason").is_some_and(Value::is_null)
                        || (!ch.contains_key("reason") && status_changed)
                    {
                        updated.remove("reason");
                    }
                    if updated.get("blocker").is_some_and(Value::is_null)
                        || (!ch.contains_key("blocker") && status_changed)
                    {
                        updated.remove("blocker");
                    }
                    if updated.get("evidence").is_some_and(Value::is_null)
                        || (!ch.contains_key("evidence") && status_changed)
                    {
                        updated.remove("evidence");
                    }
                    tasks[*idx] = Value::Object(updated);
                }
            }
        }
    }

    validate_completion_evidence(previous, &tasks)?;
    validate_cancelled_reasons(previous, &tasks)?;

    let mut patch_summary = BoardPatchSummary::default();
    let mut in_place_conversions: Vec<Value> = Vec::new();

    // 2. Optional prune_terminal / prune_statuses: archive completed/cancelled rows
    //    off the active board in one call while preserving 100% of task_history.
    let mut prune_status_set: HashSet<&str> = HashSet::new();
    if args
        .get("prune_terminal")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        prune_status_set.insert("completed");
        prune_status_set.insert("cancelled");
    }
    if let Some(arr) = args.get("prune_statuses").and_then(Value::as_array) {
        for item in arr {
            if let Some(st) = item.as_str() {
                if matches!(st, "completed" | "cancelled") {
                    prune_status_set.insert(st);
                } else {
                    return Err(crate::error::value(format!(
                        "prune_statuses only supports terminal statuses 'completed' or 'cancelled', got {}",
                        py_repr_str(st)
                    )));
                }
            }
        }
    }
    if !prune_status_set.is_empty() {
        let mut kept = Vec::with_capacity(tasks.len());
        for task in tasks {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if prune_status_set.contains(status) {
                if let Some(title) = task.get("title").and_then(Value::as_str) {
                    patch_summary.removed_titles.push(title.to_owned());
                }
                patch_summary.pruned_terminal += 1;
            } else {
                kept.push(task);
            }
        }
        tasks = kept;
    }

    // 1. Optional prune_orphaned_dispatches: turn open rows whose active_dispatch
    //    assignment is verified missing or terminal (never touches live workers)
    //    into accountable cancelled rows with an explicit generated reason. The
    //    cancelled row stays on this board so the next prune/remove update departs
    //    from a terminal state with its reason preserved in task_history.
    let prune_orphans = args
        .get("prune_orphaned_dispatches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if prune_orphans {
        if let Some(orphans) = orphaned_assignment_ids {
            let mut kept = Vec::with_capacity(tasks.len());
            for mut task in tasks {
                let status = task.get("status").and_then(Value::as_str).unwrap_or("");
                let orphan_aid = if OPEN_TASK_STATUSES.contains(&status) {
                    task.get("blocker")
                        .and_then(Value::as_object)
                        .filter(|b| {
                            b.get("kind").and_then(Value::as_str) == Some("active_dispatch")
                        })
                        .and_then(|b| b.get("assignmentId"))
                        .and_then(Value::as_str)
                        .filter(|aid| orphans.contains(*aid))
                        .map(str::to_owned)
                } else {
                    None
                };
                if let Some(aid) = orphan_aid {
                    if let Some(obj) = task.as_object_mut() {
                        obj.insert("status".to_owned(), Value::String("cancelled".to_owned()));
                        obj.insert(
                            "reason".to_owned(),
                            Value::String(collapse_ws(&format!(
                                "orphaned dispatch {aid}: its worker assignment is missing or terminal; auto-cancelled by prune_orphaned_dispatches"
                            ))),
                        );
                        obj.remove("blocker");
                        obj.remove("evidence");
                    }
                    patch_summary.cancelled_orphaned += 1;
                    in_place_conversions.push(task.clone());
                }
                kept.push(task);
            }
            tasks = kept;
        }
    }

    // 2b. Optional prune_limits: turn open terminal external limits
    //     (needs_external_resource with unavailable: true) into accountable
    //     cancelled rows with an explicit generated reason, kept on this board so
    //     a later prune/remove update departs from a terminal state with its reason.
    let prune_limits = args
        .get("prune_limits")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if prune_limits {
        let mut kept = Vec::with_capacity(tasks.len());
        for mut task in tasks {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if OPEN_TASK_STATUSES.contains(&status) && task_is_limit(&task) {
                let resource = task
                    .pointer("/blocker/resource")
                    .and_then(Value::as_str)
                    .unwrap_or("external resource");
                let limit = task
                    .pointer("/blocker/limit")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let detail = if limit.trim().is_empty() {
                    format!("{resource} is unavailable; auto-cancelled by prune_limits")
                } else {
                    format!("{resource} is unavailable ({limit}); auto-cancelled by prune_limits")
                };
                if let Some(obj) = task.as_object_mut() {
                    obj.insert("status".to_owned(), Value::String("cancelled".to_owned()));
                    obj.insert("reason".to_owned(), Value::String(collapse_ws(&detail)));
                    obj.remove("blocker");
                    obj.remove("evidence");
                }
                patch_summary.cancelled_limits += 1;
                in_place_conversions.push(task.clone());
            }
            kept.push(task);
        }
        tasks = kept;
    }

    // 3. Optional patch-mode remove_titles: remove exact titles in O(K) tokens.
    if let Some(rem_val) = args.get("remove_titles") {
        let rem_arr = rem_val
            .as_array()
            .ok_or_else(|| crate::error::value("remove_titles must be an array"))?;
        let mut to_remove: HashMap<String, usize> = HashMap::new();
        for item in rem_arr {
            let title = item
                .as_str()
                .ok_or_else(|| crate::error::value("remove_titles entries must be strings"))?;
            *to_remove.entry(title.to_owned()).or_insert(0) += 1;
        }
        if !to_remove.is_empty() {
            let already_pruned: HashSet<String> =
                patch_summary.removed_titles.iter().cloned().collect();
            let mut kept = Vec::with_capacity(tasks.len());
            for task in tasks {
                let title = task.get("title").and_then(Value::as_str).unwrap_or("");
                if let Some(remaining) = to_remove.get_mut(title) {
                    if *remaining > 0 {
                        *remaining -= 1;
                        patch_summary.removed_titles.push(title.to_owned());
                        patch_summary.removed_explicit += 1;
                        continue;
                    }
                }
                kept.push(task);
            }
            let unmatched: Vec<String> = to_remove
                .into_iter()
                .filter(|(title, rem)| *rem > 0 && !already_pruned.contains(title))
                .map(|(title, _)| title)
                .collect();
            if !unmatched.is_empty() {
                let mut sorted_unmatched = unmatched;
                sorted_unmatched.sort();
                let first = &sorted_unmatched[0];
                let closest = closest_board_titles(&kept, first);
                let hint = if closest.is_empty() {
                    String::new()
                } else {
                    let listed = closest
                        .iter()
                        .map(|t| py_repr_str(t))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("; closest existing titles: {listed}")
                };
                return Err(crate::error::value(format!(
                    "remove_titles title {} was not found on the current board{hint}",
                    py_repr_str(first)
                )));
            }
            tasks = kept;
        }
    }

    validate_open_rows_retained(previous, &tasks, false, &in_place_conversions)?;

    let summary = match args.get("summary") {
        Some(s) => s.clone(),
        None => previous.get("summary").cloned().unwrap_or(Value::Null),
    };
    Ok((json!({"summary": summary, "tasks": tasks}), patch_summary))
}

pub fn board_texts(board: &Value) -> Vec<String> {
    let mut texts = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |s: &str| {
        if seen.insert(s.to_owned()) {
            texts.push(s.to_owned());
        }
    };
    if let Some(s) = board.get("summary").and_then(Value::as_str) {
        push(s);
    }
    if let Some(tasks) = board.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            if let Some(t) = task.get("title").and_then(Value::as_str) {
                push(t);
            }
            for field in ["progress", "reason", "evidence"] {
                if let Some(v) = task.get(field).and_then(Value::as_str) {
                    push(v);
                }
            }
        }
    }
    texts
}

pub fn stored_translations(value: &Value, target: Option<&str>) -> HashMap<String, String> {
    let Some(t) = target else {
        return HashMap::new();
    };
    let Some(stored) = value.get("translation").and_then(Value::as_object) else {
        return HashMap::new();
    };
    if stored.get("target").and_then(Value::as_str) != Some(t) {
        return HashMap::new();
    }
    let mut map = HashMap::new();
    if let Some(texts) = stored.get("texts").and_then(Value::as_array) {
        for entry in texts {
            if let (Some(src), Some(txt)) = (
                entry.get("source").and_then(Value::as_str),
                entry.get("text").and_then(Value::as_str),
            ) {
                map.insert(src.to_owned(), txt.to_owned());
            }
        }
    }
    map
}

pub fn build_translation(
    target: Option<&str>,
    translations: &HashMap<String, String>,
    board: &Value,
) -> Option<Value> {
    let t = target?;
    let texts: Vec<Value> = board_texts(board)
        .into_iter()
        .filter_map(|src| {
            translations
                .get(&src)
                .map(|txt| json!({"source": src, "text": txt}))
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(json!({"target": t, "texts": texts}))
    }
}

pub fn head_key(owner: i64, project: &str) -> String {
    let raw = py_json_dumps(&Value::String(project.to_owned()), false, false, false);
    format!("{owner}:{}", sha256_hex(raw.as_bytes()))
}

pub fn plan_from_board(board: &Value) -> Value {
    let todos: Vec<Value> = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| {
            tasks
                .iter()
                .filter(|t| t.get("status").and_then(Value::as_str) != Some("cancelled"))
                .map(|t| {
                    json!({
                        "content": t.get("title").cloned().unwrap_or(Value::Null),
                        "status": t.get("status").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "todos": todos,
        "explanation": board.get("summary").cloned().unwrap_or(Value::Null),
    })
}

pub fn board_from_plan(
    previous: &Value,
    todos: &[Value],
    explanation: &str,
) -> Result<Option<Value>, RpcError> {
    let mut notes: HashMap<(String, String), &Value> = HashMap::new();
    let mut dues: HashMap<String, Value> = HashMap::new();
    if let Some(prev_tasks) = previous.get("tasks").and_then(Value::as_array) {
        for task in prev_tasks {
            let title = task
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let status = task
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            notes.insert((title.clone(), status), task);
            if let Some(due) = task.get("due") {
                dues.insert(title, due.clone());
            }
        }
    }
    let mut tasks = Vec::with_capacity(todos.len());
    for (idx, item) in todos.iter().enumerate() {
        let number = idx + 1;
        let title = item.get("content").and_then(Value::as_str).unwrap_or("");
        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
        if !PLAN_STATUSES.contains(&status) {
            return Err(crate::error::value(format!(
                "item {number} is {status}, which no task-board status shows: keep it pending and name what it waits for in reason with update_task_progress"
            )));
        }
        if title.contains('\n') || title.contains('\r') {
            return Err(crate::error::value(format!(
                "item {number} spans several lines; a task-board task is one line"
            )));
        }
        let mut task = Map::new();
        task.insert("title".to_owned(), Value::String(title.to_owned()));
        task.insert("status".to_owned(), Value::String(status.to_owned()));
        if let Some(earlier) = notes.get(&(title.to_owned(), status.to_owned())).copied() {
            for field in ["progress", "reason", "blocker", "evidence"] {
                if let Some(val) = earlier.get(field) {
                    task.insert(field.to_owned(), val.clone());
                }
            }
        }
        if let Some(due) = dues.get(title) {
            task.insert("due".to_owned(), due.clone());
        }
        tasks.push(Value::Object(task));
    }
    validate_open_rows_retained(previous, &tasks, true, &[])?;
    if !previous.is_null() {
        let summary = previous.get("summary").cloned().unwrap_or(Value::Null);
        return Ok(Some(json!({"summary": summary, "tasks": tasks})));
    }
    if tasks.is_empty() {
        return Ok(None);
    }
    let line = collapse_ws(explanation);
    let summary = if !line.is_empty() {
        line
    } else {
        tasks
            .iter()
            .find(|t| t.get("status").and_then(Value::as_str) == Some("in_progress"))
            .or_else(|| tasks.first())
            .and_then(|t| t.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    Ok(Some(json!({"summary": summary, "tasks": tasks})))
}

pub fn check_task_reasons(tasks: &[Value]) -> Result<(), RpcError> {
    for task in tasks {
        if let Some(obj) = task.as_object() {
            if obj.contains_key("reason") {
                let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
                let verified_free_completed = status == "completed"
                    && obj
                        .get("reason")
                        .and_then(Value::as_str)
                        .is_some_and(is_explicit_verified_free);
                if !REASON_STATUSES.contains(&status) && !verified_free_completed {
                    let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
                    return Err(crate::error::value(format!(
                        "task {}: reason is only for pending (a note beside its blocker) or cancelled (why it stopped), or `verified-free: <reason>` for a completed row without other evidence",
                        py_repr_str(title)
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Apply `mark_commitments_woken` update to a head record; returns `(changed, next_head)`.
pub fn mark_commitments_woken_pure(
    head: &Value,
    commitments: &[Value],
    now_ms: i64,
    via: &str,
    command_id: &str,
    disposition: &str,
) -> (bool, Value) {
    let mut updated = head.clone();
    let Some(receipts) = updated
        .as_object_mut()
        .and_then(|m| m.get_mut("commitments"))
        .and_then(Value::as_array_mut)
    else {
        return (false, updated);
    };
    let mut changed = false;
    for due in commitments {
        let Some(title) = due.get("title").and_then(Value::as_str) else {
            continue;
        };
        let Some(due_at) = due.get("dueAt").and_then(strict_i64) else {
            continue;
        };
        if let Some(receipt) = receipts
            .iter_mut()
            .find(|r| r.get("title").and_then(Value::as_str) == Some(title))
        {
            let Some(robj) = receipt.as_object_mut() else {
                continue;
            };
            if robj.get("state").and_then(Value::as_str) != Some("open")
                || robj.get("dueAt").and_then(strict_i64) != Some(due_at)
            {
                continue;
            }
            if robj
                .get("wake")
                .and_then(Value::as_object)
                .and_then(|w| w.get("dueAt"))
                .and_then(strict_i64)
                == Some(due_at)
            {
                continue;
            }
            robj.insert(
                "wake".to_owned(),
                json!({
                    "dueAt": due_at,
                    "at": now_ms,
                    "via": via,
                    "commandId": command_id,
                    "disposition": disposition,
                }),
            );
            changed = true;
        }
    }
    (changed, updated)
}

/// Merge new translation strings into a board head; returns `None` if unchanged.
pub fn attach_board_translation_pure(
    current_head: &Value,
    scope: &Value,
    target: &str,
    texts: &Map<String, Value>,
) -> Option<Value> {
    let board = current_head.get("board")?;
    let mut merged = stored_translations(current_head, Some(target));
    for (src, val) in texts {
        if let Some(s) = val.as_str() {
            let norm = collapse_ws(s);
            if !norm.is_empty() {
                merged.insert(src.clone(), norm);
            }
        }
    }
    let next_translation = build_translation(Some(target), &merged, board);
    let prev_translation = current_head.get("translation");
    if next_translation.as_ref() == prev_translation {
        return None;
    }
    let mut next_head = Map::new();
    next_head.insert("scope".to_owned(), scope.clone());
    next_head.insert("board".to_owned(), board.clone());
    if let Some(tr) = next_translation {
        next_head.insert("translation".to_owned(), tr);
    }
    if current_head.get("commitments").is_some_and(is_truthy) {
        if let Some(c) = current_head.get("commitments") {
            next_head.insert("commitments".to_owned(), c.clone());
        }
    }
    for field in ["taskKeys", "historyDelta"] {
        if let Some(v) = current_head.get(field) {
            next_head.insert(field.to_owned(), v.clone());
        }
    }
    Some(Value::Object(next_head))
}

// ── coordinator_board_rebase pure logic ─────────────────────────────────

pub fn check_replacement_removals(snapshot: &Value, request: &Value) -> Result<(), RpcError> {
    let mut before: HashMap<&str, i64> = HashMap::new();
    if let Some(tasks) = snapshot
        .get("board")
        .and_then(|b| b.get("tasks"))
        .and_then(Value::as_array)
    {
        for row in tasks {
            if let Some(t) = row.get("title").and_then(Value::as_str) {
                *before.entry(t).or_insert(0) += 1;
            }
        }
    }
    let mut after: HashMap<&str, i64> = HashMap::new();
    if let Some(tasks) = request.get("tasks").and_then(Value::as_array) {
        for row in tasks {
            if let Some(t) = row.get("title").and_then(Value::as_str) {
                *after.entry(t).or_insert(0) += 1;
            }
        }
    }
    let mut removed: HashMap<&str, i64> = HashMap::new();
    for (t, count) in before {
        let rem = count - after.get(t).copied().unwrap_or(0);
        if rem > 0 {
            removed.insert(t, rem);
        }
    }
    let mut named: HashMap<&str, i64> = HashMap::new();
    if let Some(arr) = request.get("remove_titles").and_then(Value::as_array) {
        for item in arr {
            if let Some(t) = item.as_str() {
                *named.entry(t).or_insert(0) += 1;
            }
        }
    }
    if removed != named {
        return Err(crate::error::value(
            "For a complete replacement, explicitly list every omitted task title in remove_titles (repeat duplicate titles), or keep those tasks on the board.",
        ));
    }
    Ok(())
}

pub fn check_checklist_removals(snapshot: &Value, todos: &[Value]) -> Result<(), RpcError> {
    let mut active: HashMap<&str, i64> = HashMap::new();
    if let Some(tasks) = snapshot
        .get("board")
        .and_then(|b| b.get("tasks"))
        .and_then(Value::as_array)
    {
        for row in tasks {
            if row.get("status").and_then(Value::as_str) != Some("cancelled") {
                if let Some(t) = row.get("title").and_then(Value::as_str) {
                    *active.entry(t).or_insert(0) += 1;
                }
            }
        }
    }
    let mut retained: HashMap<&str, i64> = HashMap::new();
    for row in todos {
        if let Some(c) = row.get("content").and_then(Value::as_str) {
            *retained.entry(c).or_insert(0) += 1;
        }
    }
    for (t, count) in active {
        if count > retained.get(t).copied().unwrap_or(0) {
            return Err(crate::error::value(
                "The checklist would remove board tasks. Keep them, or explicitly remove them with update_task_progress after reading the complete board.",
            ));
        }
    }
    Ok(())
}

fn find_unique_task<'a>(board: &'a Value, title: &str) -> Result<Option<&'a Value>, RpcError> {
    let matches: Vec<&Value> = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|t| t.get("title").and_then(Value::as_str) == Some(title))
                .collect()
        })
        .unwrap_or_default();
    if matches.len() > 1 {
        return Err(crate::error::value(format!(
            "ambiguous open-row task update(s) {}: an update cannot tell which same-title or renamed row is being edited, so an open row could be lost; keep the open row unchanged and give each duplicate a distinct title in a complete replacement (a renamed open row keeps its fields and has exactly one matching new title; list the old title in remove_titles), then edit or close it by exact title; terminal rows need completed with evidence (or `verified-free: <reason>`) or cancelled with a non-empty reason before prune or remove",
            py_repr_str(title)
        )));
    }
    Ok(matches.first().copied())
}

// remove_titles consumes occurrences in board order. Compare that order within
// each requested title so unrelated board edits cannot block cleanup.
fn removal_rows<'a>(board: &'a Value, titles: &HashSet<&str>) -> HashMap<&'a str, Vec<&'a Value>> {
    let mut rows = HashMap::<_, Vec<_>>::new();
    let Some(tasks) = board.get("tasks").and_then(Value::as_array) else {
        return rows;
    };
    for task in tasks {
        let Some(title) = task.get("title").and_then(Value::as_str) else {
            continue;
        };
        if titles.contains(title) {
            rows.entry(title).or_default().push(task);
        }
    }
    rows
}

enum Desired<'a> {
    NoIntent,
    Missing,
    Value(&'a Value),
}

fn field_changed(before: &Value, current: &Value, field: &str, desired: Desired<'_>) -> bool {
    let old = before.get(field);
    let new = current.get(field);
    if old == new {
        return false;
    }
    match desired {
        Desired::NoIntent => true,
        Desired::Missing => new.is_some(),
        Desired::Value(v) => new != Some(v),
    }
}

pub fn check_board_patch_conflict(
    before: &Value,
    current: &Value,
    request: &Value,
) -> Result<(), RpcError> {
    if let Some(summary) = request.get("summary") {
        if field_changed(before, current, "summary", Desired::Value(summary)) {
            return Err(crate::error::task_board_changed("TaskBoardChanged"));
        }
    }
    if let Some(changes) = request.get("changes").and_then(Value::as_array) {
        for change in changes {
            let Some(ch) = change.as_object() else {
                continue;
            };
            let title = ch.get("title").and_then(Value::as_str).unwrap_or("");
            let old = find_unique_task(before, title)?;
            let new = find_unique_task(current, title)?;
            if old.is_none() != new.is_none() {
                return Err(crate::error::task_board_changed("TaskBoardChanged"));
            }
            let (Some(old_t), Some(new_t)) = (old, new) else {
                continue;
            };
            let mut fields: HashSet<&str> = ch
                .keys()
                .map(String::as_str)
                .filter(|&k| k != "title")
                .collect();
            fields.insert("status");
            if ch.contains_key("status") {
                fields.insert("reason");
                fields.insert("blocker");
            }
            for field in fields {
                let desired = match ch.get(field) {
                    None => Desired::NoIntent,
                    Some(Value::Null) if matches!(field, "reason" | "blocker") => Desired::Missing,
                    Some(v) => Desired::Value(v),
                };
                if field_changed(old_t, new_t, field, desired) {
                    return Err(crate::error::task_board_changed("TaskBoardChanged"));
                }
            }
        }
    }
    if let Some(removals) = request.get("remove_titles").and_then(Value::as_array) {
        let titles: HashSet<_> = removals.iter().filter_map(Value::as_str).collect();
        if !titles.is_empty() && removal_rows(before, &titles) != removal_rows(current, &titles) {
            return Err(crate::error::task_board_changed("TaskBoardChanged"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocker_schema() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("active_dispatch".to_owned(), json!(["assignmentId"]));
        m.insert(
            "blocked_by_dependency".to_owned(),
            json!(["assignmentId", "grantRevision"]),
        );
        m.insert(
            "needs_external_resource".to_owned(),
            json!(["resource", "check"]),
        );
        m.insert("needs_owner_decision".to_owned(), json!(["question"]));
        m.insert("next_action".to_owned(), json!(["action"]));
        m
    }

    #[test]
    fn blocker_problem_idle_detection_and_phase_reconciliation_work() {
        let schema = blocker_schema();
        assert!(pending_help().contains("active_dispatch"));
        assert!(pending_help().contains("needs_external_resource"));

        assert_eq!(
            blocker_problem(&json!("not-an-object"), &schema).as_deref(),
            Some("is not a typed blocker object")
        );
        assert!(blocker_problem(&json!({"kind": "bogus"}), &schema)
            .unwrap()
            .contains("names no known blocker kind"));
        assert!(blocker_problem(
            &json!({"kind": "active_dispatch", "assignmentId": "  "}),
            &schema
        )
        .unwrap()
        .contains("without assignmentId"));
        assert_eq!(
            blocker_problem(
                &json!({"kind": "active_dispatch", "assignmentId": "a1"}),
                &schema
            ),
            None
        );

        // needs_external_resource XOR (ownerAction vs unavailable+limit)
        assert!(blocker_problem(
            &json!({"kind": "needs_external_resource", "resource": "GPU", "check": "nvidia-smi", "ownerAction": "buy", "unavailable": true}),
            &schema
        )
        .unwrap()
        .contains("both ownerAction and unavailable"));
        assert!(blocker_problem(
            &json!({"kind": "needs_external_resource", "resource": "GPU", "check": "nvidia-smi"}),
            &schema
        )
        .unwrap()
        .contains("without ownerAction or unavailable"));
        assert!(blocker_problem(
            &json!({"kind": "needs_external_resource", "resource": "GPU", "check": "nvidia-smi", "unavailable": true}),
            &schema
        )
        .unwrap()
        .contains("unavailable without limit"));
        assert_eq!(
            blocker_problem(
                &json!({"kind": "needs_external_resource", "resource": "GPU", "check": "nvidia-smi", "unavailable": true, "limit": "benchmark skipped"}),
                &schema
            ),
            None
        );

        // generic_action, task_is_limit, task_is_idle, idle_task_keys
        assert!(generic_action("wait and monitor more"));
        assert!(!generic_action("run cargo test -p tofu-project"));
        let limit_task = json!({
            "status": "pending",
            "blocker": {"kind": "needs_external_resource", "unavailable": true}
        });
        assert!(task_is_limit(&limit_task));
        let running = HashSet::from(["a-run".to_owned()]);
        let dep_phases = HashMap::from([
            ("a-dead".to_owned(), "delivered".to_owned()),
            ("a-live".to_owned(), "running".to_owned()),
        ]);
        let tasks = vec![
            json!({"status": "pending"}),
            json!({"status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "a-run"}}),
            json!({"status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "a-gone"}}),
            json!({"status": "pending", "blocker": {"kind": "blocked_by_dependency", "assignmentId": "a-dead"}}),
            json!({"status": "pending", "blocker": {"kind": "blocked_by_dependency", "assignmentId": "a-live"}}),
            json!({"status": "pending", "blocker": {"kind": "next_action", "action": "keep waiting"}}),
            json!({"status": "completed"}),
        ];
        let keys: Vec<String> = (0..tasks.len()).map(|i| format!("k{i}")).collect();
        assert_eq!(
            idle_task_keys(&tasks, &keys, &running, &dep_phases),
            vec!["k0", "k2", "k3", "k5"]
        );

        // reconcile_work_phases downgrades conflicting positive phases to "unknown".
        let mut work = json!({
            "rows": [{"assignmentId": "a1", "phase": "running"}],
            "additionalRequests": [{"rows": [{"assignmentId": "a2", "phase": "delivered"}]}]
        });
        let mut projected = vec![
            json!({"assignmentId": "a1", "status": "in_progress", "phase": "awaiting_review", "conversationId": "c1", "lastEvidenceAt": 100}),
            json!({"assignmentId": "a2", "status": "completed", "phase": "running"}),
        ];
        assert!(reconcile_work_phases(&mut work, Some(&mut projected)));
        assert_eq!(work["rows"][0]["phase"], "unknown");
        assert_eq!(projected[0]["phase"], "unknown");
        assert!(projected[0].get("conversationId").is_none());
        assert!(projected[0].get("lastEvidenceAt").is_none());
        // Completed task does not conflict with work phase.
        assert_eq!(
            work["additionalRequests"][0]["rows"][0]["phase"],
            "delivered"
        );

        // idle_evidence_inputs separates still-running vs settled assignments.
        let head = json!({
            "board": {"tasks": [
                {"blocker": {"kind": "active_dispatch", "assignmentId": "a-live"}},
                {"blocker": {"kind": "active_dispatch", "assignmentId": "a-done"}}
            ]}
        });
        let work_ev = json!({
            "rows": [
                {"assignmentId": "a-live", "phase": "running"},
                {"assignmentId": "a-done", "phase": "delivered"}
            ]
        });
        let (run_ids, settled) = idle_evidence_inputs(&head, &work_ev, None);
        assert_eq!(run_ids, vec!["a-live".to_owned()]);
        assert_eq!(settled.get("a-done").map(String::as_str), Some("delivered"));
    }

    #[test]
    fn orphaned_worker_exposes_idle_dispatch_and_dependency_until_recovery() {
        let tasks = [
            json!({"title": "Build", "status": "pending",
                "blocker": {"kind": "active_dispatch", "assignmentId": "worker"}}),
            json!({"title": "Test", "status": "pending",
                "blocker": {"kind": "blocked_by_dependency", "assignmentId": "worker", "revision": 3}}),
            json!({"title": "Docs", "status": "pending",
                "blocker": {"kind": "active_dispatch", "assignmentId": "other"}}),
        ];
        let keys = ["a".repeat(32), "b".repeat(32), "c".repeat(32)];
        for phase in ["active", "orphaned", "queued", "unknown"] {
            let state = crate::mailbox_progress_ops::finalize_progress_read_state(&json!({
                "stable": true, "evidence_allowed": true,
                "head": {"board": {"tasks": tasks}}, "task_keys": keys,
                "work_evidence": {"requestId": "request", "rows": [
                    {"assignmentId": "worker", "phase": phase, "taskKeys": [keys[0]]},
                    {"assignmentId": "other", "phase": "active", "taskKeys": [keys[2]]}
                ]},
                "projected_rows": [
                    {"taskKey": keys[0], "status": "pending", "assignmentId": "worker", "phase": phase},
                    {"taskKey": keys[1], "status": "pending", "phase": "waiting"},
                    {"taskKey": keys[2], "status": "pending", "assignmentId": "other", "phase": "active"}
                ]
            }));
            let phases = HashMap::from([("worker".to_owned(), phase.to_owned())]);
            let wait =
                classify_pending_wait_kind(&tasks[1], None, None, Some(&phases), Some("waiting"));
            if phase == "orphaned" {
                assert_eq!(state["idleTaskKeys"], json!([keys[0], keys[1]]));
                assert_eq!(wait, PendingWaitKind::ReadyToDispatch);
            } else {
                assert_eq!(state["idleTaskKeys"], json!([]), "{phase}");
                assert_eq!(wait, PendingWaitKind::Dependency, "{phase}");
            }
        }
    }

    #[test]
    fn board_from_update_plan_conversions_and_translations_work() {
        let prev = json!({
            "summary": "S",
            "tasks": [{"title": "T1", "status": "pending", "reason": "waiting", "blocker": {"kind": "next_action", "action": "run"}}]
        });
        let updated = board_from_update(
            &prev,
            &json!({"changes": [
                {"title": "T1", "status": "completed", "evidence": "src/lib.rs; cargo test -p t passed"},
                {"title": "T2", "status": "in_progress", "reason": null}
            ]}),
        )
        .unwrap();
        assert_eq!(updated["tasks"][0]["status"], "completed");
        assert_eq!(
            updated["tasks"][0]["evidence"],
            "src/lib.rs; cargo test -p t passed"
        );
        assert!(updated["tasks"][0].get("blocker").is_none());
        assert!(updated["tasks"][0].get("reason").is_none());
        assert_eq!(updated["tasks"][1]["title"], "T2");
        assert!(updated["tasks"][1].get("reason").is_none());

        // Validation errors on first board without summary, duplicate change title, new task without status, ambiguous title.
        assert_eq!(
            board_from_update(&Value::Null, &json!({"changes": []})),
            Err(crate::error::value(
                "summary is required to create the first task board"
            ))
        );
        assert_eq!(
            board_from_update(
                &prev,
                &json!({"changes": [{"title": "T1", "status": "in_progress"}, {"title": "T1", "status": "completed"}]})
            ),
            Err(crate::error::value("specify one change per title: 'T1'"))
        );
        assert_eq!(
            board_from_update(&prev, &json!({"changes": [{"title": "BrandNew"}]})),
            Err(crate::error::value(
                "new task 'BrandNew' needs status; to edit a task, use its exact title"
            ))
        );
        let dup_prev = json!({"summary": "S", "tasks": [{"title": "Dup", "status": "pending"}, {"title": "Dup", "status": "in_progress"}]});
        assert_eq!(
            board_from_update(
                &dup_prev,
                &json!({"changes": [{"title": "Dup", "status": "completed"}]})
            ),
            Err(crate::error::value(
                "title 'Dup' is ambiguous; distinguish the tasks with a complete replacement that gives each duplicate a distinct title (list the old title in remove_titles), then edit by exact title"
            ))
        );

        // plan_from_board omits cancelled; board_from_plan preserves notes/due and validates status/newlines.
        let board_with_cancel = json!({
            "summary": "Goal",
            "tasks": [
                {"title": "A", "status": "in_progress", "progress": "half", "due": "2026-12-10T00:00:00Z"},
                {"title": "Drop", "status": "cancelled", "reason": "obsolete"}
            ]
        });
        let plan = plan_from_board(&board_with_cancel);
        assert_eq!(
            plan["todos"],
            json!([{"content": "A", "status": "in_progress"}])
        );
        let rebuilt = board_from_plan(
            &board_with_cancel,
            &[json!({"content": "A", "status": "in_progress"})],
            "",
        )
        .unwrap()
        .unwrap();
        assert_eq!(rebuilt["tasks"][0]["progress"], "half");
        assert_eq!(rebuilt["tasks"][0]["due"], "2026-12-10T00:00:00Z");

        assert_eq!(board_from_plan(&Value::Null, &[], "").unwrap(), None);
        assert_eq!(
            board_from_plan(&Value::Null, &[json!({"content": "X", "status": "cancelled"})], ""),
            Err(crate::error::value(
                "item 1 is cancelled, which no task-board status shows: keep it pending and name what it waits for in reason with update_task_progress"
            ))
        );
        assert_eq!(
            board_from_plan(
                &Value::Null,
                &[json!({"content": "line1\nline2", "status": "pending"})],
                ""
            ),
            Err(crate::error::value(
                "item 1 spans several lines; a task-board task is one line"
            ))
        );

        // check_task_reasons refuses reason on in_progress/completed.
        assert_eq!(
            check_task_reasons(&[json!({"title": "A", "status": "completed", "reason": "done"})]),
            Err(crate::error::value(
                "task 'A': reason is only for pending (a note beside its blocker) or cancelled (why it stopped), or `verified-free: <reason>` for a completed row without other evidence"
            ))
        );
        assert_eq!(
            check_task_reasons(&[json!({
                "title": "A",
                "status": "completed",
                "reason": "verified-free: docs-only change, no executable path"
            })]),
            Ok(())
        );
        assert_eq!(
            check_task_reasons(&[json!({"title": "A", "status": "pending", "reason": "note"})]),
            Ok(())
        );

        // Translations, head_key, and mark_commitments_woken_pure.
        assert!(head_key(7, "/repo").starts_with("7:"));
        let head = json!({
            "scope": {"owner": 1},
            "board": {"summary": "S", "tasks": [{"title": "T1", "status": "pending"}]},
            "commitments": [{"title": "T1", "state": "open", "dueAt": 1000}]
        });
        let (changed1, woken1) = mark_commitments_woken_pure(
            &head,
            &[json!({"title": "T1", "dueAt": 1000})],
            1500,
            "schedule",
            "cmd-1",
            "woken",
        );
        assert!(changed1);
        assert_eq!(woken1["commitments"][0]["wake"]["commandId"], "cmd-1");
        let (changed2, _) = mark_commitments_woken_pure(
            &woken1,
            &[json!({"title": "T1", "dueAt": 1000})],
            1600,
            "schedule",
            "cmd-2",
            "woken",
        );
        assert!(!changed2);

        let mut tr_map = Map::new();
        tr_map.insert("S".to_owned(), json!("摘要"));
        tr_map.insert("T1".to_owned(), json!("任务一"));
        let tr_head =
            attach_board_translation_pure(&head, &json!({"owner": 1}), "zh", &tr_map).unwrap();
        assert_eq!(tr_head["translation"]["target"], "zh");
        assert!(
            attach_board_translation_pure(&tr_head, &json!({"owner": 1}), "zh", &tr_map).is_none()
        );
    }

    #[test]
    fn completion_evidence_is_required_for_moving_rows_and_stale_evidence_clears() {
        let prev = json!({
            "summary": "S",
            "tasks": [
                {"title": "Build", "status": "in_progress"},
                {"title": "Legacy done", "status": "completed"}
            ]
        });
        // Moving to completed without evidence is refused and names the row.
        let err = board_from_update(
            &prev,
            &json!({"changes": [{"title": "Build", "status": "completed"}]}),
        )
        .expect_err("completed row without evidence must be refused");
        assert!(
            err.message.contains("Build") && err.message.contains("evidence"),
            "{}",
            err.message
        );
        // A complete replacement introducing an unverified completed row is refused.
        let err = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [{"title": "New done", "status": "completed"}]
            }),
        )
        .expect_err("new completed row without evidence must be refused");
        assert!(err.message.contains("New done"), "{}", err.message);
        // Concrete evidence succeeds.
        let ok = board_from_update(
            &prev,
            &json!({"changes": [{
                "title": "Build",
                "status": "completed",
                "evidence": "commit abc123; cargo test -p foo passed"
            }]}),
        )
        .unwrap();
        assert_eq!(
            ok["tasks"][0]["evidence"],
            "commit abc123; cargo test -p foo passed"
        );
        // Explicit verified-free reason is accepted instead.
        let ok_free = board_from_update(
            &prev,
            &json!({"changes": [{
                "title": "Build",
                "status": "completed",
                "reason": "verified-free: prose-only change"
            }]}),
        )
        .unwrap();
        assert!(task_completion_evidence_valid(&ok_free["tasks"][0]));
        // Legacy untouched completed row stays allowed, and stale evidence is
        // cleared on a status change so re-completing requires fresh evidence.
        let reopened = board_from_update(
            &ok,
            &json!({"changes": [{"title": "Build", "status": "in_progress"}]}),
        )
        .unwrap();
        assert!(reopened["tasks"][0].get("evidence").is_none());
        let err = board_from_update(
            &reopened,
            &json!({"changes": [{"title": "Build", "status": "completed"}]}),
        )
        .expect_err("re-completing after stale evidence cleared must be refused");
        assert!(err.message.contains("Build") && err.message.contains("evidence"));
        let legacy_kept = board_from_update(
            &prev,
            &json!({"changes": [{"title": "Build", "status": "completed", "evidence": "file.rs"}]}),
        )
        .unwrap();
        assert_eq!(legacy_kept["tasks"][1]["status"], "completed");
        assert!(legacy_kept["tasks"][1].get("evidence").is_none());
    }

    #[test]
    fn replacement_checklist_and_patch_conflict_checks_return_exact_errors() {
        let snap = json!({"board": {"tasks": [{"title": "A"}, {"title": "B"}, {"title": "B"}]}});
        let req_missing = json!({"tasks": [{"title": "A"}], "remove_titles": ["B"]});
        assert_eq!(
            check_replacement_removals(&snap, &req_missing),
            Err(crate::error::value(
                "For a complete replacement, explicitly list every omitted task title in remove_titles (repeat duplicate titles), or keep those tasks on the board."
            ))
        );
        let req_ok = json!({"tasks": [{"title": "A"}], "remove_titles": ["B", "B"]});
        assert_eq!(check_replacement_removals(&snap, &req_ok), Ok(()));

        // Checklist removals refuses omitting non-cancelled tasks, ignores cancelled.
        let snap_cl = json!({"board": {"tasks": [
            {"title": "Keep", "status": "pending"},
            {"title": "Old", "status": "cancelled"}
        ]}});
        assert_eq!(
            check_checklist_removals(&snap_cl, &[json!({"content": "Keep"})]),
            Ok(())
        );
        assert_eq!(
            check_checklist_removals(&snap_cl, &[]),
            Err(crate::error::value(
                "The checklist would remove board tasks. Keep them, or explicitly remove them with update_task_progress after reading the complete board."
            ))
        );

        // Board patch conflict detection: concurrent summary change, concurrent status conflict vs idempotent match.
        let before = json!({"summary": "S0", "tasks": [{"title": "T1", "status": "pending", "progress": "p0"}]});
        let current_same_intent = json!({"summary": "S1", "tasks": [{"title": "T1", "status": "completed", "progress": "p0"}]});
        assert_eq!(
            check_board_patch_conflict(
                &before,
                &current_same_intent,
                &json!({"summary": "S1", "changes": [{"title": "T1", "status": "completed"}]})
            ),
            Ok(())
        );
        let current_conflict = json!({"summary": "S2", "tasks": [{"title": "T1", "status": "in_progress", "progress": "p0"}]});
        assert_eq!(
            check_board_patch_conflict(
                &before,
                &current_conflict,
                &json!({"summary": "S1", "changes": [{"title": "T1", "status": "completed"}]})
            ),
            Err(crate::error::task_board_changed("TaskBoardChanged"))
        );
        let current_deleted = json!({"summary": "S0", "tasks": []});
        assert_eq!(
            check_board_patch_conflict(
                &before,
                &current_deleted,
                &json!({"changes": [{"title": "T1", "status": "completed"}]})
            ),
            Err(crate::error::task_board_changed("TaskBoardChanged"))
        );
    }

    #[test]
    fn removal_after_read_keeps_the_live_task_key_and_assignment() {
        let before = json!({"summary": "Retrying", "tasks": [
            {"title": "Build", "status": "cancelled", "reason": "Worker failed"},
            {"title": "Build", "status": "cancelled", "reason": "Retry interrupted"},
            {"title": "Build", "status": "in_progress",
             "blocker": {"kind": "active_dispatch", "assignmentId": "replacement"}}
        ]});
        let patch = json!({"remove_titles": ["Build", "Build"]});
        assert_eq!(check_board_patch_conflict(&before, &before, &patch), Ok(()));
        let edit = json!({"changes": [{"title": "Build", "status": "completed"}]});
        let err = check_board_patch_conflict(&before, &before, &edit)
            .expect_err("editing a duplicate title must fail closed");
        assert!(
            err.message.contains("ambiguous")
                && err.message.contains("Build")
                && err.message.contains("complete replacement")
                && err.message.contains("remove_titles"),
            "{}",
            err.message
        );
        let after = board_from_update(&before, &patch).unwrap();
        assert_eq!(after["tasks"], json!([before["tasks"][2]]));
        let keys = ["failed", "interrupted", "live"].map(String::from);
        assert_eq!(
            crate::task_history::plan_transition_match_existing(&before, &keys, &after),
            [Some(keys[2].clone())]
        );

        let mut reordered = before.clone();
        reordered["tasks"].as_array_mut().unwrap().swap(0, 2);
        assert_eq!(
            check_board_patch_conflict(&before, &reordered, &patch),
            Err(crate::error::task_board_changed("TaskBoardChanged"))
        );
    }

    #[test]
    fn removal_after_read_refuses_a_newly_dispatched_task() {
        let before = json!({"summary": "Retrying", "tasks": [
            {"title": "Prepare", "status": "completed"}
        ]});
        let current = json!({"summary": "Retrying", "tasks": [
            before["tasks"][0],
            {"title": "Build", "status": "in_progress",
             "blocker": {"kind": "active_dispatch", "assignmentId": "replacement"}}
        ]});
        assert_eq!(
            check_board_patch_conflict(&before, &current, &json!({"remove_titles": ["Prepare"]})),
            Ok(())
        );
        assert_eq!(
            check_board_patch_conflict(&before, &current, &json!({"remove_titles": ["Build"]})),
            Err(crate::error::task_board_changed("TaskBoardChanged"))
        );
    }

    #[test]
    fn patch_mode_remove_titles_prune_terminal_prune_orphans_and_title_suggestions_work() {
        let mut tasks = Vec::new();
        for i in 0..250 {
            tasks.push(
                json!({"title": format!("Done task {i}"), "status": "completed", "progress": "ok"}),
            );
        }
        for i in 0..40 {
            tasks.push(json!({"title": format!("Old cancel {i}"), "status": "cancelled", "reason": "obsolete"}));
        }
        for i in 0..8 {
            tasks.push(json!({
                "title": format!("Review r{} custom1: RSI project stories", i + 1),
                "status": "in_progress",
                "blocker": {"kind": "active_dispatch", "assignmentId": format!("asgn-orphan-{i}")}
            }));
        }
        tasks.push(json!({
            "title": "Live worker task",
            "status": "in_progress",
            "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-live-1"}
        }));
        tasks.push(json!({
            "title": "Duplicate cleanup row",
            "status": "pending",
            "blocker": {"kind": "next_action", "action": "run check"}
        }));
        let prev = json!({"summary": "300 tasks", "tasks": tasks});
        let orphans: HashSet<String> = (0..8).map(|i| format!("asgn-orphan-{i}")).collect();

        // prune_terminal prunes the 290 terminal rows, while prune_orphaned_dispatches
        // converts the 8 orphaned open rows to accountable cancelled rows with a
        // generated reason instead of dropping them straight into history.
        let (converted, summary) = board_from_update_with_orphans(
            &prev,
            &json!({
                "prune_terminal": true,
                "prune_orphaned_dispatches": true,
                "summary": "Clean board preserving accountable rows"
            }),
            Some(&orphans),
        )
        .unwrap();
        assert_eq!(summary.pruned_terminal, 290);
        assert_eq!(summary.cancelled_orphaned, 8);
        assert_eq!(summary.removed_titles.len(), 290);
        assert_eq!(converted["tasks"].as_array().unwrap().len(), 10);
        let converted_tasks = converted["tasks"].as_array().unwrap();
        assert!(converted_tasks
            .iter()
            .all(|t| t["title"] != "Live worker task" || t["status"] == "in_progress"));
        for i in 0..8 {
            let title = format!("Review r{} custom1: RSI project stories", i + 1);
            let row = converted_tasks
                .iter()
                .find(|t| t["title"] == title)
                .expect("converted orphan row stays on the board");
            assert_eq!(row["status"], "cancelled");
            assert!(
                row["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("orphaned dispatch")),
                "converted orphan row must carry a generated reason: {row}"
            );
        }

        // remove_titles of a pending row is refused; it must be cancelled with a
        // reason first (or completed with evidence), then removed next step.
        let err = board_from_update_with_orphans(
            &converted,
            &json!({"remove_titles": ["Duplicate cleanup row"]}),
            None,
        )
        .unwrap_err();
        assert!(
            err.message.contains("Duplicate cleanup row")
                && err.message.contains("completed")
                && err.message.contains("evidence")
                && err.message.contains("cancelled")
                && err.message.contains("reason"),
            "{}",
            err.message
        );
        let cancelled = board_from_update(&converted, &json!({
            "changes": [{"title": "Duplicate cleanup row", "status": "cancelled", "reason": "obsolete duplicate"}]
        }))
        .unwrap();
        let (without_duplicate, summary) = board_from_update_with_orphans(
            &cancelled,
            &json!({"remove_titles": ["Duplicate cleanup row"]}),
            None,
        )
        .unwrap();
        assert_eq!(summary.removed_explicit, 1);
        assert_eq!(
            summary.removed_titles,
            vec!["Duplicate cleanup row".to_owned()]
        );
        assert_eq!(without_duplicate["tasks"].as_array().unwrap().len(), 9);
        let (next, summary) = board_from_update_with_orphans(
            &without_duplicate,
            &json!({
                "prune_terminal": true,
                "summary": "Clean board with 1 live task"
            }),
            None,
        )
        .unwrap();
        assert_eq!(summary.pruned_terminal, 8);
        assert_eq!(summary.removed_titles.len(), 8);
        assert_eq!(next["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(next["tasks"][0]["title"], "Live worker task");
        assert_eq!(next["summary"], "Clean board with 1 live task");

        // Closest title suggestions when changes[] omits status on a shortened title.
        let err = board_from_update(
            &prev,
            &json!({"changes": [{"title": "Review r1: RSI project stories", "progress": "done"}]}),
        )
        .unwrap_err();
        assert!(
            err.message.contains("closest existing titles:")
                && err
                    .message
                    .contains("Review r1 custom1: RSI project stories"),
            "expected closest title hint, got: {}",
            err.message
        );

        // prune_statuses selectively removes only cancelled while keeping completed.
        let (only_cancel, s2) =
            board_from_update_with_orphans(&prev, &json!({"prune_statuses": ["cancelled"]}), None)
                .unwrap();
        assert_eq!(s2.pruned_terminal, 40);
        assert_eq!(only_cancel["tasks"].as_array().unwrap().len(), 260);
    }

    #[test]
    fn wait_kind_classification_dangling_decisions_terminal_limits_and_prune_limits_work() {
        let active_qs = HashSet::from(["hg_live_1".to_owned()]);
        let running = HashSet::from(["asgn-live".to_owned()]);
        let dep_phases = HashMap::from([
            ("asgn-dep-live".to_owned(), "active".to_owned()),
            ("asgn-dep-done".to_owned(), "delivered".to_owned()),
        ]);

        let tasks = vec![
            json!({
                "title": "Ready work",
                "status": "pending",
                "blocker": {"kind": "next_action", "action": "run benchmark"}
            }),
            json!({
                "title": "Real owner decision",
                "status": "pending",
                "blocker": {"kind": "needs_owner_decision", "questionId": "hg_live_1", "question": "Ship v2?"}
            }),
            json!({
                "title": "Fabricated decision id",
                "status": "pending",
                "blocker": {"kind": "needs_owner_decision", "questionId": "stop-then-resume-compute-2026-12-12", "question": "Resume?"}
            }),
            json!({
                "title": "Actionable GPU wait",
                "status": "pending",
                "blocker": {"kind": "needs_external_resource", "resource": "GPU 0", "check": "nvidia-smi", "ownerAction": "Wait for slot"}
            }),
            json!({
                "title": "Terminal external limit",
                "status": "pending",
                "blocker": {"kind": "needs_external_resource", "resource": "H100 cluster", "check": "sinfo", "unavailable": true, "limit": "unbenchmarked"}
            }),
            json!({
                "title": "Pending zombie dispatch",
                "status": "pending",
                "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-dead"}
            }),
            json!({
                "title": "Pending live dispatch",
                "status": "pending",
                "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-live"}
            }),
            json!({
                "title": "Live dependency wait",
                "status": "pending",
                "blocker": {"kind": "blocked_by_dependency", "assignmentId": "asgn-dep-live", "revision": 1}
            }),
            json!({
                "title": "Settled dependency ready",
                "status": "pending",
                "blocker": {"kind": "blocked_by_dependency", "assignmentId": "asgn-dep-done", "revision": 1}
            }),
            json!({
                "title": "Unclassified legacy pending",
                "status": "pending"
            }),
        ];

        assert_eq!(
            classify_pending_wait_kind(
                &tasks[0],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::ReadyToDispatch
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[1],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::OwnerDecision
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[2],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::DanglingDecision
        );
        assert!(task_is_dangling_decision(&tasks[2], &active_qs));
        assert!(!task_is_dangling_decision(&tasks[1], &active_qs));
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[3],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::ExternalResource
        );
        assert!(task_is_actionable_external_wait(
            &tasks[3],
            1_700_000_000_000
        ));
        assert!(!task_is_actionable_external_wait(
            &tasks[4],
            1_700_000_000_000
        ));
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[4],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::TerminalLimit
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[5],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::OrphanedDispatch
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[6],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::ActiveDispatch
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[7],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::Dependency
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[8],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::ReadyToDispatch
        );
        assert_eq!(
            classify_pending_wait_kind(
                &tasks[9],
                Some(&active_qs),
                Some(&running),
                Some(&dep_phases),
                None
            ),
            PendingWaitKind::Unclassified
        );

        let diag = summarize_wait_diagnostics(
            &tasks,
            None,
            Some(&active_qs),
            Some(&running),
            Some(&dep_phases),
        );
        assert_eq!(diag.ready_to_dispatch, 2);
        assert_eq!(diag.owner_decision, 1);
        assert_eq!(diag.dangling_decision, 1);
        assert_eq!(diag.external_resource, 1);
        assert_eq!(diag.terminal_limit, 1);
        assert_eq!(diag.orphaned_dispatch, 1);
        assert_eq!(diag.active_dispatch, 1);
        assert_eq!(diag.dependency, 1);
        assert_eq!(diag.unclassified, 1);
        assert_eq!(diag.actionable_revive_count(), 5);

        // prune_limits and prune_orphaned_dispatches never drop open rows directly:
        // each target becomes an accountable cancelled row with a generated reason
        // on this board, and a later prune_terminal archives it from that terminal state.
        let prev = json!({"summary": "Mixed pending", "tasks": tasks});
        let orphans = HashSet::from(["asgn-dead".to_owned()]);
        let (next, summary) = board_from_update_with_orphans(
            &prev,
            &json!({"prune_limits": true, "prune_orphaned_dispatches": true}),
            Some(&orphans),
        )
        .unwrap();
        assert_eq!(summary.cancelled_limits, 1);
        assert_eq!(summary.cancelled_orphaned, 1);
        assert!(summary.removed_titles.is_empty());
        let next_tasks = next["tasks"].as_array().unwrap();
        assert_eq!(next_tasks.len(), tasks.len());
        for (title, needle) in [
            ("Terminal external limit", "prune_limits"),
            ("Pending zombie dispatch", "orphaned dispatch asgn-dead"),
        ] {
            let row = next_tasks
                .iter()
                .find(|t| t["title"] == title)
                .unwrap_or_else(|| panic!("converted row {title} must stay on board"));
            assert_eq!(row["status"], "cancelled");
            assert!(
                row["reason"].as_str().is_some_and(|r| r.contains(needle)),
                "converted row {title} needs a generated reason: {row}"
            );
            assert!(row.get("blocker").is_none());
        }
        let kept_titles: Vec<&str> = next_tasks
            .iter()
            .filter_map(|t| t["title"].as_str())
            .collect();
        assert!(kept_titles.contains(&"Actionable GPU wait"));
        assert!(kept_titles.contains(&"Pending live dispatch"));
        // The converted cancelled rows may be pruned on the next update.
        let (pruned, psummary) =
            board_from_update_with_orphans(&next, &json!({"prune_terminal": true}), None).unwrap();
        assert_eq!(psummary.pruned_terminal, 2);
        let pruned_titles: Vec<&str> = pruned["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["title"].as_str())
            .collect();
        assert!(!pruned_titles.contains(&"Terminal external limit"));
        assert!(!pruned_titles.contains(&"Pending zombie dispatch"));
    }

    #[test]
    fn owner_reply_external_resource_is_not_revivable_but_recheckable_external_wait_is() {
        let owner_reply_row = json!({
            "title": "Owner chooses arming flag",
            "status": "pending",
            "blocker": {
                "kind": "needs_external_resource",
                "resource": "Owner 选择 arming 旗标（--pad fixed vs --pad-width N）",
                "check": "owner 在本对话的答复",
                "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`"
            }
        });
        let recheckable_row = json!({
            "title": "Wait for GPU slot",
            "status": "pending",
            "blocker": {
                "kind": "needs_external_resource",
                "resource": "GPU 0",
                "check": "nvidia-smi free > 40GB",
                "ownerAction": "Wait for slot"
            }
        });
        let empty_q: HashSet<String> = HashSet::new();

        let owner_reply_kind =
            classify_pending_wait_kind(&owner_reply_row, Some(&empty_q), None, None, None);
        assert_eq!(owner_reply_kind, PendingWaitKind::OwnerAction);
        assert!(!owner_reply_kind.is_revivable());
        assert!(!task_is_actionable_external_wait(
            &owner_reply_row,
            1_700_000_000_000
        ));
        assert!(!blocker_is_recheckable_external(
            owner_reply_row.get("blocker").unwrap()
        ));

        let recheckable_kind =
            classify_pending_wait_kind(&recheckable_row, Some(&empty_q), None, None, None);
        assert_eq!(recheckable_kind, PendingWaitKind::ExternalResource);
        assert!(recheckable_kind.is_revivable());
        assert!(task_is_actionable_external_wait(
            &recheckable_row,
            1_700_000_000_000
        ));
        assert!(blocker_is_recheckable_external(
            recheckable_row.get("blocker").unwrap()
        ));

        let diag = summarize_wait_diagnostics(
            &[owner_reply_row, recheckable_row],
            None,
            Some(&empty_q),
            None,
            None,
        );
        assert_eq!(diag.external_resource, 1);
        assert_eq!(diag.owner_decision, 0);
        assert_eq!(diag.owner_action, 1);
        assert_eq!(diag.actionable_revive_count(), 1);
    }

    #[test]
    fn board_needs_revival_true_for_ready_dangling_external_and_orphaned_rows() {
        let board = json!({
            "revision": 4,
            "tasks": [
                {"title": "Ready task", "status": "pending",
                 "blocker": {"kind": "next_action", "action": "run the test suite"}},
                {"title": "Dangling decision", "status": "pending",
                 "blocker": {"kind": "needs_owner_decision", "questionId": "q-gone", "question": "Which?"}},
                {"title": "External wait", "status": "pending",
                 "blocker": {"kind": "needs_external_resource", "resource": "GPU",
                             "check": "nvidia-smi", "ownerAction": "wait"}},
                {"title": "Orphaned dispatch", "status": "pending",
                 "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-dead"}}
            ]
        });
        let keys: Vec<String> = ["k-ready", "k-dangling", "k-external", "k-orphaned"]
            .iter()
            .map(|k| (*k).to_owned())
            .collect();
        let live = HashSet::new();
        let questions = HashSet::new();
        let rows = build_board_evidence_rows(&board, &keys, &live, &questions);
        let assessment = board_revival_assessment(&board, &live, &rows, 1_700_000_000_000);
        assert!(assessment.needs_revival());
        assert_eq!(assessment.ready_to_dispatch, 1);
        assert_eq!(assessment.dangling_decision, 1);
        assert_eq!(assessment.recheckable_external_wait, 1);
        assert_eq!(assessment.orphaned_dispatch, 1);
        assert_eq!(assessment.ready_task_keys, vec!["k-ready".to_owned()]);
        assert_eq!(
            assessment.dangling_decision_task_keys,
            vec!["k-dangling".to_owned()]
        );
        assert_eq!(
            assessment.recheckable_external_wait_task_keys,
            vec!["k-external".to_owned()]
        );
        assert_eq!(assessment.orphaned_task_keys, vec!["k-orphaned".to_owned()]);
        assert!(board_needs_revival(&board, &live, &rows, 1_700_000_000_000));
    }

    #[test]
    fn board_needs_revival_true_for_unverified_in_progress_and_false_when_live() {
        let board = json!({
            "revision": 5,
            "tasks": [
                {"title": "Bare in progress", "status": "in_progress"}
            ]
        });
        let keys = vec!["k-unverified".to_owned()];
        let live = HashSet::new();
        let questions = HashSet::new();
        let rows = build_board_evidence_rows(&board, &keys, &live, &questions);
        assert_eq!(rows[0]["phase"], json!("unverified"));
        let assessment = board_revival_assessment(&board, &live, &rows, 1_700_000_000_000);
        assert_eq!(assessment.unverified_in_progress, 1);
        assert_eq!(
            assessment.unverified_in_progress_task_keys,
            vec!["k-unverified".to_owned()]
        );
        assert!(board_needs_revival(&board, &live, &rows, 1_700_000_000_000));

        // Any live assignment suppresses revival: the Worker settlement wake owns the turn.
        let running: HashSet<String> = HashSet::from(["asgn-live".to_owned()]);
        assert!(!board_needs_revival(
            &board,
            &running,
            &rows,
            1_700_000_000_000
        ));
    }

    #[test]
    fn board_needs_revival_false_for_clean_or_non_actionable_board() {
        let board = json!({
            "revision": 6,
            "tasks": [
                {"title": "Done", "status": "completed"},
                {"title": "Cancelled", "status": "cancelled", "reason": "superseded"},
                {"title": "Waiting on owner", "status": "pending",
                 "blocker": {"kind": "needs_owner_decision", "questionId": "q-live", "question": "Pick one"}},
                {"title": "Terminal limit", "status": "pending",
                 "blocker": {"kind": "needs_external_resource", "resource": "H100",
                             "check": "nvidia-smi", "unavailable": true, "limit": "no GPU"}}
            ]
        });
        let keys: Vec<String> = ["k-done", "k-cancel", "k-owner", "k-limit"]
            .iter()
            .map(|k| (*k).to_owned())
            .collect();
        let live = HashSet::new();
        let questions: HashSet<String> = HashSet::from(["q-live".to_owned()]);
        let rows = build_board_evidence_rows(&board, &keys, &live, &questions);
        let assessment = board_revival_assessment(&board, &live, &rows, 1_700_000_000_000);
        assert_eq!(assessment.actionable_count(), 0);
        assert!(!assessment.needs_revival());
        assert!(!board_needs_revival(
            &board,
            &live,
            &rows,
            1_700_000_000_000
        ));
    }

    #[test]
    fn board_needs_revival_false_for_owner_only_external_waits_and_live_owner_decisions() {
        let now_ms = 1_797_000_000_000i64;
        let board = json!({
            "revision": 7,
            "tasks": [
                {"title": "ICML 绑定门", "status": "pending",
                 "blocker": {
                     "kind": "needs_external_resource",
                     "resource": "OpenReview 账号激活",
                     "check": "OpenReview 账号显示已激活并绑定 ICML 2027",
                     "ownerAction": "owner 本人激活 OpenReview 账号并绑定会议"
                 }},
                {"title": "owner-only choice", "status": "pending",
                 "blocker": {
                     "kind": "needs_external_resource",
                     "resource": "owner 对 A3/A4 的决定",
                     "check": "owner 在对话里确认 A3 作者名单冻结与 A4 投稿数",
                     "ownerAction": "在对话里选择并确认 A3/A4"
                 }},
                {"title": "ownerOnly flag", "status": "pending",
                 "blocker": {
                     "kind": "needs_external_resource",
                     "resource": "绑定门",
                     "check": "外部站点显示已绑定",
                     "ownerAction": "owner 操作",
                     "ownerOnly": true
                 }},
                {"title": "Live owner decision", "status": "pending",
                 "blocker": {
                     "kind": "needs_owner_decision",
                     "questionId": "hg_live",
                     "question": "Which venue?"
                 }},
                {"title": "Future next review", "status": "pending",
                 "blocker": {
                     "kind": "needs_external_resource",
                     "resource": "GPU 0",
                     "check": "nvidia-smi free > 40GB",
                     "ownerAction": "Wait for slot"
                 },
                 "nextReviewAt": now_ms + 3_600_000i64},
                {"title": "Future due wait", "status": "pending",
                 "blocker": {
                     "kind": "needs_external_resource",
                     "resource": "GPU 1",
                     "check": "nvidia-smi free > 40GB",
                     "ownerAction": "Wait for slot"
                 },
                 "due": "2026-12-31T00:00:00Z"}
            ]
        });
        let keys: Vec<String> = (0..6).map(|i| format!("k-{i}")).collect();
        let live = HashSet::new();
        let questions: HashSet<String> = HashSet::from(["hg_live".to_owned()]);
        let rows = build_board_evidence_rows(&board, &keys, &live, &questions);
        assert_eq!(rows[0]["waitKind"], json!("owner_action"));
        assert_eq!(rows[1]["waitKind"], json!("owner_action"));
        assert_eq!(rows[2]["waitKind"], json!("owner_action"));
        assert_eq!(rows[3]["waitKind"], json!("owner_decision"));
        assert_eq!(rows[4]["waitKind"], json!("external_resource"));
        assert_eq!(rows[5]["waitKind"], json!("external_resource"));

        let tasks = board["tasks"].as_array().unwrap();
        for task in tasks.iter().take(4) {
            assert!(!task_is_actionable_external_wait(task, now_ms));
        }
        assert!(!task_is_actionable_external_wait(&tasks[4], now_ms));
        assert!(!task_is_actionable_external_wait(&tasks[5], now_ms));

        let assessment = board_revival_assessment(&board, &live, &rows, now_ms);
        assert_eq!(assessment.actionable_count(), 0, "{assessment:?}");
        assert!(!assessment.needs_revival());
        assert!(!board_needs_revival(&board, &live, &rows, now_ms));

        // Without evidence rows a live pending decision is not dangling either;
        // only a missing/blank questionId is.
        let fallback = board_revival_assessment(&board, &live, &[], now_ms);
        assert_eq!(fallback.actionable_count(), 0, "{fallback:?}");
        let blank_qid = json!({
            "revision": 8,
            "tasks": [{"title": "Broken decision", "status": "pending",
                       "blocker": {"kind": "needs_owner_decision", "questionId": "", "question": "?"}}]
        });
        assert!(board_needs_revival(&blank_qid, &live, &[], now_ms));

        // The future time points become actionable only once they arrive.
        let due_at = crate::commitments::due_ms(&json!("2026-12-31T00:00:00Z")).unwrap();
        let due_board = json!({
            "revision": 9,
            "tasks": [{
                "title": "Future due wait", "status": "pending",
                "blocker": {"kind": "needs_external_resource", "resource": "GPU 1",
                            "check": "nvidia-smi free > 40GB", "ownerAction": "Wait for slot"},
                "due": "2026-12-31T00:00:00Z"
            }]
        });
        let due_keys = vec!["k-due".to_owned()];
        let before_rows = build_board_evidence_rows(&due_board, &due_keys, &live, &questions);
        assert!(!board_needs_revival(
            &due_board,
            &live,
            &before_rows,
            due_at - 1
        ));
        assert!(board_needs_revival(&due_board, &live, &before_rows, due_at));

        let review_at = now_ms + 3_600_000;
        let review_board = json!({
            "revision": 10,
            "tasks": [{
                "title": "Future next review", "status": "pending",
                "blocker": {"kind": "needs_external_resource", "resource": "GPU 0",
                            "check": "nvidia-smi free > 40GB", "ownerAction": "Wait for slot"},
                "nextReviewAt": review_at
            }]
        });
        let review_keys = vec!["k-review".to_owned()];
        let review_rows = build_board_evidence_rows(&review_board, &review_keys, &live, &questions);
        assert!(!board_needs_revival(
            &review_board,
            &live,
            &review_rows,
            review_at - 1
        ));
        assert!(board_needs_revival(
            &review_board,
            &live,
            &review_rows,
            review_at
        ));
    }

    #[test]
    fn board_revival_fact_signature_tracks_actionable_facts_not_revision_or_prose() {
        let now_ms = 1_797_000_000_000i64;
        let keys = vec!["k-ready".to_owned()];
        let live = HashSet::new();
        let questions = HashSet::new();
        let board_a = json!({
            "revision": 1,
            "summary": "Probe 1: unmet, no change",
            "tasks": [{
                "title": "Run tests",
                "status": "pending",
                "progress": "rechecked at t1",
                "blocker": {"kind": "next_action", "action": "run the tests"}
            }]
        });
        let board_b = json!({
            "revision": 2,
            "summary": "Probe 2: still unmet, no change",
            "tasks": [{
                "title": "Run tests",
                "status": "pending",
                "progress": "rechecked at t2",
                "blocker": {"kind": "next_action", "action": "run the tests"}
            }]
        });
        let rows_a = build_board_evidence_rows(&board_a, &keys, &live, &questions);
        let rows_b = build_board_evidence_rows(&board_b, &keys, &live, &questions);
        let a = board_revival_assessment(&board_a, &live, &rows_a, now_ms);
        let b = board_revival_assessment(&board_b, &live, &rows_b, now_ms);
        assert!(a.needs_revival());
        assert_eq!(a.fact_signature, b.fact_signature);

        let board_c = json!({
            "revision": 3,
            "summary": "Probe 3: concrete new action",
            "tasks": [{
                "title": "Run tests",
                "status": "pending",
                "progress": "rechecked at t3",
                "blocker": {"kind": "next_action", "action": "run the full workspace suite"}
            }]
        });
        let rows_c = build_board_evidence_rows(&board_c, &keys, &live, &questions);
        let c = board_revival_assessment(&board_c, &live, &rows_c, now_ms);
        assert_ne!(a.fact_signature, c.fact_signature);
    }

    #[test]
    fn summarize_wait_diagnostics_surfaces_unverified_in_progress_and_terminal_dependencies() {
        let board = json!({
            "revision": 11,
            "tasks": [
                {"title": "Unlinked in progress", "status": "in_progress"},
                {
                    "title": "Linked active work",
                    "status": "in_progress",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-live"}
                },
                {
                    "title": "Blocked on completed upstream",
                    "status": "pending",
                    "blocker": {"kind": "blocked_by_dependency", "assignmentId": "asgn-done", "grantRevision": 1}
                },
                {
                    "title": "Blocked on running upstream",
                    "status": "pending",
                    "blocker": {"kind": "blocked_by_dependency", "assignmentId": "asgn-live", "grantRevision": 1}
                }
            ]
        });
        let tasks = board["tasks"].as_array().unwrap();
        let keys: Vec<String> = (0..4).map(|i| format!("k-{i}")).collect();
        let live: HashSet<String> = HashSet::from(["asgn-live".to_owned()]);
        let questions: HashSet<String> = HashSet::new();
        let dep_phases: HashMap<String, String> = HashMap::from([
            ("asgn-done".to_owned(), "completed".to_owned()),
            ("asgn-live".to_owned(), "active".to_owned()),
        ]);

        let evidence = build_board_evidence_rows_with_dependencies(
            &board,
            &keys,
            &live,
            &questions,
            Some(&dep_phases),
        );
        assert_eq!(evidence[0]["phase"], json!("unverified"));
        assert_eq!(evidence[1]["phase"], json!("active"));
        assert_eq!(evidence[2]["phase"], json!("ready_to_dispatch"));
        assert_eq!(evidence[2]["waitKind"], json!("ready_to_dispatch"));
        assert_eq!(evidence[3]["waitKind"], json!("dependency"));

        let diag = summarize_wait_diagnostics(
            tasks,
            Some(&evidence),
            Some(&questions),
            Some(&live),
            Some(&dep_phases),
        );
        assert_eq!(diag.unverified_in_progress, 1);
        assert_eq!(diag.ready_to_dispatch, 1);
        assert_eq!(diag.dependency, 1);
        assert_eq!(diag.orphaned_dispatch, 0);
        assert_eq!(diag.actionable_revive_count(), 2);
        assert_eq!(diag.to_json()["unverifiedInProgress"], json!(1));

        // Without prebuilt evidence and with zero live workers, unlinked in_progress is still caught.
        let empty_live: HashSet<String> = HashSet::new();
        let diag_no_ev = summarize_wait_diagnostics(
            &tasks[0..1],
            None,
            Some(&questions),
            Some(&empty_live),
            Some(&dep_phases),
        );
        assert_eq!(diag_no_ev.unverified_in_progress, 1);
    }

    #[test]
    fn open_rows_cannot_leave_without_terminal_state_and_accountable_history() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        let board1 = json!({
            "revision": 1,
            "updatedAt": 1000,
            "summary": "S",
            "tasks": [
                {"title": "Pending task", "status": "pending",
                 "blocker": {"kind": "next_action", "action": "run check"}},
                {"title": "Active task", "status": "in_progress",
                 "blocker": {"kind": "active_dispatch", "assignmentId": "asgn-live"}},
                {"title": "Legacy done", "status": "completed"},
                {"title": "Legacy cancelled", "status": "cancelled"}
            ]
        });

        // 1) remove_titles refuses pending/in_progress rows and explains the required next step.
        for title in ["Pending task", "Active task"] {
            let err = board_from_update(&board1, &json!({"remove_titles": [title]}))
                .expect_err("open row removal must be refused");
            assert!(
                err.message.contains(title)
                    && err.message.contains("completed")
                    && err.message.contains("evidence")
                    && err.message.contains("verified-free")
                    && err.message.contains("cancelled")
                    && err.message.contains("non-empty reason")
                    && err.message.contains("next update"),
                "{}",
                err.message
            );
        }

        // 2) A complete replacement omitting open rows is refused too, even when
        //    the same titles are named in remove_titles (no bypass).
        let remaining = json!([board1["tasks"][2], board1["tasks"][3]]);
        let err = board_from_update(
            &board1,
            &json!({
                "summary": "S",
                "tasks": remaining,
                "remove_titles": ["Pending task", "Active task"]
            }),
        )
        .expect_err("complete replacement omitting open rows must be refused");
        assert!(
            err.message.contains("complete replacement")
                && err.message.contains("Pending task")
                && err.message.contains("Active task"),
            "{}",
            err.message
        );

        // 3) Newly written / status-changed cancelled rows require a non-empty reason.
        for bad in [
            json!({"title": "C", "status": "cancelled"}),
            json!({"title": "C", "status": "cancelled", "reason": "   "}),
        ] {
            let err = board_from_update(&Value::Null, &json!({"summary": "S", "tasks": [bad]}))
                .expect_err("new cancelled row without reason must be refused");
            assert!(
                err.message.contains("C") && err.message.contains("non-empty reason"),
                "{}",
                err.message
            );
        }
        assert!(board_from_update(
            &Value::Null,
            &json!({"summary": "S", "tasks": [{"title": "C", "status": "cancelled", "reason": "obsolete"}]})
        )
        .is_ok());
        let err = board_from_update(
            &board1,
            &json!({"changes": [{"title": "Pending task", "status": "cancelled"}]}),
        )
        .expect_err("status change to cancelled without reason must be refused");
        assert!(err.message.contains("Pending task") && err.message.contains("reason"));
        assert!(board_from_update(
            &board1,
            &json!({"changes": [{"title": "Pending task", "status": "cancelled", "reason": "   "}]})
        )
        .is_err());

        // Legacy untouched completed/cancelled rows stay allowed.
        assert!(board_from_update(&board1, &json!({"summary": "S2"})).is_ok());
        assert!(board_from_update(
            &board1,
            &json!({"changes": [{"title": "Active task", "progress": "still running"}]})
        )
        .is_ok());

        // 4) completed still requires evidence or verified-free (legacy untouched stays allowed).
        let err = board_from_update(
            &board1,
            &json!({"changes": [{"title": "Pending task", "status": "completed"}]}),
        )
        .expect_err("completed without evidence must be refused");
        assert!(err.message.contains("Pending task") && err.message.contains("evidence"));
        let board2_tasks = board_from_update(
            &board1,
            &json!({"changes": [
                {"title": "Pending task", "status": "cancelled", "reason": "no longer needed"},
                {"title": "Active task", "status": "completed", "evidence": "commit abc123; tests passed"}
            ]}),
        )
        .unwrap();
        assert_eq!(board2_tasks["tasks"][2]["status"], "completed");
        assert!(board2_tasks["tasks"][2].get("evidence").is_none());

        let board2 = json!({
            "revision": 2,
            "updatedAt": 2000,
            "summary": "S",
            "tasks": board2_tasks["tasks"]
        });
        // Terminal rows may leave on the next update; history records the terminal
        // state with its reason/evidence rather than a dropped open row.
        let board3_tasks = board_from_update(
            &board2,
            &json!({
                "summary": "S",
                "tasks": [board2["tasks"][2], board2["tasks"][3]]
            }),
        )
        .unwrap();
        let board3 = json!({
            "revision": 3,
            "updatedAt": 3000,
            "summary": "S",
            "tasks": board3_tasks["tasks"]
        });
        let (records, keys) =
            crate::task_history::fold_boards(&scope, &[board1, board2, board3.clone()]).unwrap();
        let board3_keys: Vec<String> = keys.unwrap();
        assert_eq!(board3_keys.len(), 2);
        let by_title = |title: &str| {
            records
                .values()
                .find(|r| r["title"] == title)
                .unwrap_or_else(|| panic!("record {title}"))
        };
        let pending_rec = by_title("Pending task");
        assert_eq!(pending_rec["status"], "cancelled");
        assert_eq!(pending_rec["departedRevision"], 3);
        assert_eq!(pending_rec["reason"], "no longer needed");
        let active_rec = by_title("Active task");
        assert_eq!(active_rec["status"], "completed");
        assert_eq!(active_rec["departedRevision"], 3);
        for record in records.values() {
            let entry = crate::task_history::build_history_entry(record, Some(&board3), None, 4000)
                .unwrap();
            assert_ne!(
                entry["dropped"], true,
                "repaired history must not add dropped rows: {entry}"
            );
            if entry["status"] == "cancelled" && entry["title"] != "Legacy cancelled" {
                assert!(
                    entry["reason"]
                        .as_str()
                        .is_some_and(|r| !r.trim().is_empty()),
                    "new cancelled departure needs a reason: {entry}"
                );
            }
        }
    }

    #[test]
    fn duplicate_title_edit_cannot_drop_open_row_by_swapping_identity() {
        let prev = json!({
            "summary": "S",
            "tasks": [
                {"title": "C", "status": "pending",
                 "blocker": {"kind": "next_action", "action": "run check"}},
                {"title": "C", "status": "cancelled", "reason": "old cancelled"}
            ]
        });
        // Editing the cancelled namesake while omitting the pending namesake must
        // fail closed: title counting alone cannot prove which same-title row
        // survived, and task_history would otherwise transfer the open row's key.
        let err = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [{"title": "C", "status": "cancelled", "reason": "old cancelled", "progress": "edited"}]
            }),
        )
        .expect_err("duplicate-title edit dropping the open row must be refused");
        assert!(
            err.message.contains("ambiguous")
                && err.message.contains("C")
                && err.message.contains("completed")
                && err.message.contains("cancelled")
                && err.message.contains("reason")
                && err.message.contains("complete replacement")
                && err.message.contains("remove_titles"),
            "{}",
            err.message
        );
        // Same refusal on an unchanged-count replacement that edits the open
        // namesake itself: matching by title is ambiguous.
        let err = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [
                    {"title": "C", "status": "pending", "progress": "edited",
                     "blocker": {"kind": "next_action", "action": "run check"}},
                    {"title": "C", "status": "cancelled", "reason": "old cancelled"}
                ]
            }),
        )
        .expect_err("ambiguous duplicate-title open edit must be refused");
        assert!(err.message.contains("ambiguous") && err.message.contains("C"));
        // Keeping the open row byte-identical while editing the terminal namesake
        // is unambiguous and allowed; the open row identity survives.
        let ok = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [
                    prev["tasks"][0].clone(),
                    {"title": "C", "status": "cancelled", "reason": "old cancelled", "progress": "edited"}
                ]
            }),
        )
        .unwrap();
        assert_eq!(ok["tasks"][0], prev["tasks"][0]);
        assert_eq!(ok["tasks"][1]["progress"], json!("edited"));
        assert_eq!(ok["tasks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn patch_mode_remove_titles_open_duplicate_cannot_be_replaced_by_new_title_clone() {
        let prev = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "T", "status": "in_progress", "progress": "running"},
            {"title": "T", "status": "cancelled", "reason": "old cancelled"}
        ]});
        // Patch mode remove_titles cannot distinguish the duplicate rows and must
        // not let a new-title open clone absorb the removed open row's identity;
        // rename belongs to complete replacement only.
        let err = board_from_update(
            &prev,
            &json!({
                "changes": [{"title": "T clone", "status": "in_progress", "progress": "running"}],
                "remove_titles": ["T"]
            }),
        )
        .expect_err("patch-mode remove_titles plus new-title clone must fail closed");
        assert!(
            err.message.contains("ambiguous") && err.message.contains("T"),
            "{}",
            err.message
        );
    }

    #[test]
    fn duplicate_converted_row_removed_by_remove_titles_cannot_be_renamed_around() {
        let prev = json!({"summary": "S", "tasks": [
            {"title": "T", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
            {"title": "T", "status": "cancelled", "reason": "old cancelled"}
        ]});
        // The open row was converted in place by prune_orphaned_dispatches, then
        // the converted row was deleted by remove_titles; only the terminal
        // namesake and a new-title open clone remain in `next`.
        let converted = json!({
            "title": "T", "status": "cancelled",
            "reason": "orphaned dispatch a1: auto-cancelled by prune_orphaned_dispatches"
        });
        let next = vec![
            prev["tasks"][1].clone(),
            json!({"title": "T clone", "status": "pending",
                   "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}}),
        ];
        // Patch mode: the rename successor path belongs only to complete
        // replacement, so the removed conversion cannot be masked by T clone.
        let err = validate_open_rows_retained(&prev, &next, false, &[converted])
            .expect_err("removed converted duplicate row must fail closed");
        assert!(
            err.message.contains("ambiguous") && err.message.contains("T"),
            "{}",
            err.message
        );
        // Complete replacement keeps the explicit rename path for the open row.
        assert!(validate_open_rows_retained(&prev, &next, true, &[]).is_ok());
    }

    #[test]
    fn duplicate_rename_candidate_groups_must_be_unambiguous() {
        let prev = json!({
            "summary": "S",
            "tasks": [{"title": "T", "status": "in_progress", "progress": "running"}]
        });
        // A complete replacement that adds two identical new-title rows cannot
        // prove which one is the renamed open row; task_history would skip both
        // and drop the old key, so validation must fail closed instead.
        let err = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [
                    {"title": "N", "status": "in_progress", "progress": "running"},
                    {"title": "M", "status": "in_progress", "progress": "running"}
                ],
                "remove_titles": ["T"]
            }),
        )
        .expect_err("ambiguous rename candidates must be refused");
        assert!(
            err.message.contains("ambiguous") && err.message.contains("T"),
            "{}",
            err.message
        );
    }

    #[test]
    fn duplicate_title_open_rows_can_be_renamed_and_closed_but_never_dropped() {
        let prev = json!({
            "summary": "S",
            "tasks": [
                {"title": "C", "status": "pending",
                 "blocker": {"kind": "next_action", "action": "run check"}},
                {"title": "C", "status": "cancelled", "reason": "old cancelled"}
            ]
        });
        // Safe executable path: a complete replacement renames the open row to a
        // distinct title while keeping its fields; the old title is listed in
        // remove_titles by the tool boundary. The open obligation survives.
        let renamed = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [
                    {"title": "C renamed", "status": "pending",
                     "blocker": {"kind": "next_action", "action": "run check"}},
                    {"title": "C", "status": "cancelled", "reason": "old cancelled"}
                ],
                "remove_titles": ["C"]
            }),
        )
        .expect("complete replacement may rename the duplicate open row");
        assert_eq!(renamed["tasks"][0]["title"], json!("C renamed"));
        assert_eq!(renamed["tasks"][0]["status"], json!("pending"));
        assert_eq!(renamed["tasks"][1]["title"], json!("C"));
        // After distinguishing, changes by exact title can close the open row.
        let closed = board_from_update(
            &renamed,
            &json!({
                "changes": [{"title": "C renamed", "status": "cancelled", "reason": "superseded"}]
            }),
        )
        .expect("renamed open row can be closed with a reason");
        assert_eq!(closed["tasks"][0]["status"], json!("cancelled"));
        assert_eq!(closed["tasks"][0]["reason"], json!("superseded"));
        // A one-step rename+close whose new title changes the row fields is not a
        // rename successor; rename first keeping fields, then close by title.
        let err = board_from_update(
            &prev,
            &json!({
                "summary": "S",
                "tasks": [
                    {"title": "C closed", "status": "completed", "evidence": "verified rename close"},
                    {"title": "C", "status": "cancelled", "reason": "old cancelled"}
                ],
                "remove_titles": ["C"]
            }),
        )
        .expect_err("renamed open row must keep its fields");
        assert!(err.message.contains("ambiguous") && err.message.contains("C"));
        // Dropping the open row while only editing/removing same-title rows or
        // swapping in a different open task still fails closed.
        for args in [
            json!({"summary": "S", "tasks": [
                {"title": "C", "status": "cancelled", "reason": "old cancelled", "progress": "edited"}
            ]}),
            json!({"summary": "S", "tasks": [
                {"title": "C", "status": "cancelled", "reason": "old cancelled"},
                {"title": "Unrelated", "status": "pending",
                 "blocker": {"kind": "next_action", "action": "different work"}}
            ], "remove_titles": ["C"]}),
        ] {
            let err = board_from_update(&prev, &args)
                .expect_err("open duplicate row must not disappear without a successor");
            assert!(
                err.message.contains("C") || err.message.contains("ambiguous"),
                "{}",
                err.message
            );
        }
        // History keeps the renamed open row's identity and records no dropped
        // open row across the rename and close.
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        let mut prev_board = prev.clone();
        prev_board["revision"] = json!(1);
        prev_board["updatedAt"] = json!(1000);
        let mut renamed_board = renamed.clone();
        renamed_board["revision"] = json!(2);
        renamed_board["updatedAt"] = json!(2000);
        let mut closed_board = closed.clone();
        closed_board["revision"] = json!(3);
        closed_board["updatedAt"] = json!(3000);
        let (records, _) = crate::task_history::fold_boards(
            &scope,
            &[prev_board, renamed_board, closed_board.clone()],
        )
        .unwrap();
        assert_eq!(records.len(), 2);
        for record in records.values() {
            let entry =
                crate::task_history::build_history_entry(record, Some(&closed_board), None, 4000)
                    .unwrap();
            assert_ne!(
                entry["dropped"], true,
                "rename must not drop open history: {entry}"
            );
            assert_eq!(entry["dropped"], false, "record={record} entry={entry}");
        }
        let renamed_rec = records
            .values()
            .find(|r| r["title"] == "C renamed")
            .expect("renamed history record");
        assert_eq!(renamed_rec["status"], json!("cancelled"));
        assert_eq!(renamed_rec["formerTitles"], json!(["C"]));
        // Single-title open rows may also be renamed safely, but never omitted.
        let single = json!({"summary": "S", "tasks": [
            {"title": "Solo", "status": "pending",
             "blocker": {"kind": "next_action", "action": "run"}}
        ]});
        let solo_renamed = board_from_update(
            &single,
            &json!({"summary": "S", "tasks": [
                {"title": "Solo 2", "status": "pending",
                 "blocker": {"kind": "next_action", "action": "run"}}
            ], "remove_titles": ["Solo"]}),
        )
        .expect("complete replacement may rename a single open row");
        assert_eq!(solo_renamed["tasks"][0]["title"], json!("Solo 2"));
        let err = board_from_update(
            &single,
            &json!({"summary": "S", "tasks": [], "remove_titles": ["Solo"]}),
        )
        .expect_err("complete replacement cannot omit a single open row");
        assert!(err
            .message
            .contains("complete replacement cannot omit open task(s)"));
        // Existing duplicate probes remain fail closed: same-call conversion +
        // remove_titles, and duplicate limit removal.
        let orphans = HashSet::from(["a1".to_owned(), "a2".to_owned()]);
        let dup_orphans = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a2"}}
        ]});
        let err = board_from_update_with_orphans(
            &dup_orphans,
            &json!({"prune_orphaned_dispatches": true, "remove_titles": ["Dup", "Dup"]}),
            Some(&orphans),
        )
        .expect_err("duplicate orphan convert + remove must be refused");
        assert!(err.message.contains("ambiguous") && err.message.contains("Dup"));
    }

    #[test]
    fn prune_conversions_and_remove_titles_cannot_drop_duplicate_open_rows() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        let orphans = HashSet::from(["a1".to_owned(), "a2".to_owned()]);

        // Probe A: single-title pending orphan + remove_titles in the same call is refused.
        let single = json!({"summary": "S", "tasks": [
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}}
        ]});
        let err = board_from_update_with_orphans(
            &single,
            &json!({"prune_orphaned_dispatches": true, "remove_titles": ["Dup"]}),
            Some(&orphans),
        )
        .expect_err("convert + remove in one call must be refused");
        assert!(
            err.message.contains("Dup") && err.message.contains("open"),
            "{}",
            err.message
        );

        // Probe B: two duplicate-title orphan open rows cleared by remove_titles in
        // the same call as prune_orphaned_dispatches must fail closed.
        let dup_orphans = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a2"}}
        ]});
        let err = board_from_update_with_orphans(
            &dup_orphans,
            &json!({"prune_orphaned_dispatches": true, "remove_titles": ["Dup", "Dup"]}),
            Some(&orphans),
        )
        .expect_err("duplicate orphan convert + remove must be refused");
        assert!(
            err.message.contains("ambiguous") && err.message.contains("Dup"),
            "{}",
            err.message
        );
        let (records, _) =
            crate::task_history::fold_boards(&scope, std::slice::from_ref(&dup_orphans)).unwrap();
        assert_eq!(records.len(), 2);
        for rec in records.values() {
            assert_eq!(rec["status"], "pending");
            assert!(rec.get("departedRevision").is_none());
            assert!(rec.get("reason").is_none());
        }

        // Probe C: duplicate-title [pending orphan, in_progress live] + prune_orphaned
        // + remove_titles deletes the converted pending row; both board orders fail.
        let dup_mixed = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
            {"title": "Dup", "status": "in_progress",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a-live"}}
        ]});
        for board in [
            dup_mixed.clone(),
            json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
                dup_mixed["tasks"][1].clone(),
                dup_mixed["tasks"][0].clone()
            ]}),
        ] {
            let err = board_from_update_with_orphans(
                &board,
                &json!({"prune_orphaned_dispatches": true, "remove_titles": ["Dup"]}),
                Some(&orphans),
            )
            .expect_err("duplicate mixed convert + remove must be refused");
            assert!(
                err.message.contains("ambiguous") && err.message.contains("Dup"),
                "{}",
                err.message
            );
            let (records, _) =
                crate::task_history::fold_boards(&scope, std::slice::from_ref(&board)).unwrap();
            assert_eq!(records.len(), 2);
            for rec in records.values() {
                assert!(rec.get("departedRevision").is_none());
                assert!(rec.get("reason").is_none());
            }
        }

        // Probe E: one call converts in place; a second call prunes cancelled.
        // History records cancelled departures with the generated reason, never
        // dropped=true or an empty reason.
        let (converted, summary) = board_from_update_with_orphans(
            &dup_orphans,
            &json!({"prune_orphaned_dispatches": true}),
            Some(&orphans),
        )
        .expect("in-place conversion");
        assert_eq!(summary.cancelled_orphaned, 2);
        assert!(summary.removed_titles.is_empty());
        assert_eq!(converted["tasks"].as_array().unwrap().len(), 2);
        for row in converted["tasks"].as_array().unwrap() {
            assert_eq!(row["status"], "cancelled");
            assert!(row["reason"]
                .as_str()
                .is_some_and(|r| r.contains("orphaned dispatch")));
        }
        let mut converted_board = converted.clone();
        converted_board["revision"] = json!(2);
        converted_board["updatedAt"] = json!(2000);
        let (pruned, psummary) = board_from_update_with_orphans(
            &converted_board,
            &json!({"prune_statuses": ["cancelled"]}),
            None,
        )
        .expect("second-step prune of converted cancelled rows");
        assert_eq!(psummary.pruned_terminal, 2);
        assert!(pruned["tasks"].as_array().unwrap().is_empty());
        let mut pruned_board = pruned.clone();
        pruned_board["revision"] = json!(3);
        pruned_board["updatedAt"] = json!(3000);
        let (records, _) = crate::task_history::fold_boards(
            &scope,
            &[dup_orphans.clone(), converted_board, pruned_board.clone()],
        )
        .unwrap();
        assert_eq!(records.len(), 2);
        for rec in records.values() {
            assert_eq!(rec["status"], "cancelled");
            assert_eq!(rec["departedRevision"], 3);
            assert!(rec["reason"]
                .as_str()
                .is_some_and(|r| r.contains("orphaned dispatch")));
            let entry =
                crate::task_history::build_history_entry(rec, Some(&pruned_board), None, 4000)
                    .unwrap();
            assert_eq!(entry["onBoard"], false);
            assert_eq!(entry["dropped"], false);
            assert!(entry["reason"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()));
        }
    }

    #[test]
    fn duplicate_limit_removal_is_refused_and_convert_then_prune_terminal_is_accountable() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        // Probe 3: duplicate-title prune_limits + remove_titles in one call is refused.
        let dup_limits = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "Lim", "status": "pending",
             "blocker": {"kind": "needs_external_resource", "resource": "GPU A",
                         "check": "nvidia-smi", "unavailable": true, "limit": "no quota"}},
            {"title": "Lim", "status": "pending",
             "blocker": {"kind": "needs_external_resource", "resource": "GPU B",
                         "check": "nvidia-smi", "unavailable": true, "limit": "no quota"}}
        ]});
        let err = board_from_update_with_orphans(
            &dup_limits,
            &json!({"prune_limits": true, "remove_titles": ["Lim", "Lim"]}),
            None,
        )
        .expect_err("duplicate limit convert + remove must be refused");
        assert!(
            err.message.contains("ambiguous") && err.message.contains("Lim"),
            "{}",
            err.message
        );
        let (records, _) =
            crate::task_history::fold_boards(&scope, std::slice::from_ref(&dup_limits)).unwrap();
        assert_eq!(records.len(), 2);
        for rec in records.values() {
            assert_eq!(rec["status"], "pending");
            assert!(rec.get("departedRevision").is_none());
        }
        // Mixed duplicate limit + live in_progress also refuses same-call removal
        // of the converted limit row (both board orders).
        let mixed_limit = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "Lim", "status": "pending",
             "blocker": {"kind": "needs_external_resource", "resource": "GPU A",
                         "check": "nvidia-smi", "unavailable": true, "limit": "no quota"}},
            {"title": "Lim", "status": "in_progress",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a-live"}}
        ]});
        for board in [
            mixed_limit.clone(),
            json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
                mixed_limit["tasks"][1].clone(),
                mixed_limit["tasks"][0].clone()
            ]}),
        ] {
            let err = board_from_update_with_orphans(
                &board,
                &json!({"prune_limits": true, "remove_titles": ["Lim"]}),
                None,
            )
            .expect_err("mixed limit convert + remove must be refused");
            assert!(
                err.message.contains("ambiguous") && err.message.contains("Lim"),
                "{}",
                err.message
            );
        }

        // Probe 4: normal prune_orphaned_dispatches conversion followed by
        // prune_terminal archives cancelled rows carrying their generated reason.
        let orphans = HashSet::from(["a1".to_owned(), "a2".to_owned()]);
        let dup_orphans = json!({"revision": 1, "updatedAt": 1000, "summary": "S", "tasks": [
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
            {"title": "Dup", "status": "pending",
             "blocker": {"kind": "active_dispatch", "assignmentId": "a2"}}
        ]});
        let (converted, summary) = board_from_update_with_orphans(
            &dup_orphans,
            &json!({"prune_orphaned_dispatches": true}),
            Some(&orphans),
        )
        .expect("in-place conversion");
        assert_eq!(summary.cancelled_orphaned, 2);
        assert!(summary.removed_titles.is_empty());
        let mut converted_board = converted.clone();
        converted_board["revision"] = json!(2);
        converted_board["updatedAt"] = json!(2000);
        let (pruned, psummary) = board_from_update_with_orphans(
            &converted_board,
            &json!({"prune_terminal": true}),
            None,
        )
        .expect("prune_terminal archives converted cancelled rows");
        assert_eq!(psummary.pruned_terminal, 2);
        assert!(pruned["tasks"].as_array().unwrap().is_empty());
        let mut pruned_board = pruned.clone();
        pruned_board["revision"] = json!(3);
        pruned_board["updatedAt"] = json!(3000);
        let (records, _) = crate::task_history::fold_boards(
            &scope,
            &[dup_orphans, converted_board, pruned_board.clone()],
        )
        .unwrap();
        assert_eq!(records.len(), 2);
        for rec in records.values() {
            assert_eq!(rec["status"], "cancelled");
            assert_eq!(rec["departedRevision"], 3);
            assert!(rec["reason"]
                .as_str()
                .is_some_and(|r| r.contains("orphaned dispatch")));
            let entry =
                crate::task_history::build_history_entry(rec, Some(&pruned_board), None, 4000)
                    .unwrap();
            assert_eq!(entry["onBoard"], false);
            assert_eq!(entry["dropped"], false);
            assert!(entry["reason"]
                .as_str()
                .is_some_and(|r| !r.trim().is_empty()));
        }
    }

    #[test]
    fn legacy_dropped_history_rows_stay_unchanged_while_repaired_boards_add_none() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        let legacy_a = json!({
            "revision": 1,
            "updatedAt": 1000,
            "summary": "Legacy",
            "tasks": [{"title": "Legacy open", "status": "pending"}]
        });
        let legacy_b = json!({"revision": 2, "updatedAt": 2000, "summary": "Legacy", "tasks": []});
        let repaired_c = json!({
            "revision": 3,
            "updatedAt": 3000,
            "summary": "Repaired",
            "tasks": [{"title": "New done", "status": "completed", "evidence": "commit def456"}]
        });
        let (records, _) = crate::task_history::fold_boards(
            &scope,
            &[legacy_a, legacy_b.clone(), repaired_c.clone()],
        )
        .unwrap();
        let legacy = records
            .values()
            .find(|r| r["title"] == "Legacy open")
            .unwrap();
        assert_eq!(legacy["status"], "pending");
        assert_eq!(legacy["departedRevision"], 2);
        let legacy_entry =
            crate::task_history::build_history_entry(legacy, Some(&repaired_c), None, 4000)
                .unwrap();
        assert_eq!(legacy_entry["dropped"], true);
        assert_eq!(legacy_entry["onBoard"], false);
        let new_done = records.values().find(|r| r["title"] == "New done").unwrap();
        let new_entry =
            crate::task_history::build_history_entry(new_done, Some(&repaired_c), None, 4000)
                .unwrap();
        assert_eq!(new_entry["dropped"], false);
        assert_eq!(new_entry["status"], "completed");
    }
}
