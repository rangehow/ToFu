//! Shared contract authority for first-class multi-conversation supervision.
//!
//! Single source of truth for the five standard primitives:
//! - `conversations_snapshot`
//! - `conversation_tail`
//! - `conversation_create`
//! - `conversation_intervene`
//! - `conversation_watch`
//!
//! Shared across `tofu-core-rs` (LLM tools + `tofu-engine serve`),
//! `tofu-front-host` (v4 HTTP endpoints + PushHub/SSE bridge), and
//! `tofu-server` (composed execution host) so HTTP, CLI, and LLM tools never
//! diverge on state classification, `state_sig`, pending-question extraction,
//! audit schema, or anti-cycle protection.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

/// Contract identifier matching `contracts/conversation_supervision_v1.schema.json`.
pub const CONTRACT_ID: &str = "tofu.conversation-supervision/v1";

/// Owner-scoped storage namespace for event-driven conversation watch subscriptions.
pub const WATCH_NAMESPACE: &str = "conversation.supervision.watch.v1";

/// Owner-scoped storage namespace for immutable supervision intervention & creation audits.
pub const AUDIT_NAMESPACE: &str = "conversation.supervision.audit.v1";

/// Owner-scoped storage namespace for directed supervision edges (`supervisor -> target`)
/// used to enforce acyclic supervision (preventing self-control and mutual-control deadlocks).
pub const EDGES_NAMESPACE: &str = "conversation.supervision.edges.v1";

/// Canonical tool names for the five standard conversation supervision primitives.
pub const SUPERVISION_TOOL_NAMES: [&str; 5] = [
    "conversations_snapshot",
    "conversation_tail",
    "conversation_create",
    "conversation_intervene",
    "conversation_watch",
];

/// Read-only supervision primitives (safe for `Watchdog` and parallel execution).
pub const SUPERVISION_READ_ONLY_TOOLS: [&str; 2] = ["conversations_snapshot", "conversation_tail"];

/// Wildcard target sentinel meaning "all active conversations under the same owner except self".
pub const WATCH_WILDCARD: &str = "*";

/// PushHub notification taskId for owner-wide supervision state transition events.
pub const PUSH_SUPERVISION_TASK_ID: &str = "__supervision__";

/// Typed error code when a conversation attempts to intervene on or watch itself.
pub const ERR_SELF_CONTROL_FORBIDDEN: &str = "self_control_forbidden";

/// Typed error code when an intervention or watch would close a control cycle.
pub const ERR_SUPERVISION_CYCLE_FORBIDDEN: &str = "supervision_cycle_forbidden";

/// Typed error code when `action="answer"` targets a conversation with zero open questions.
pub const ERR_NO_PENDING_QUESTION: &str = "no_pending_question";

/// Typed error code when `action="answer"` omits `guidance_id` and multiple questions are open.
pub const ERR_AMBIGUOUS_PENDING_QUESTION: &str = "ambiguous_pending_question";

/// High-SNR lifecycle classification for any owned conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    WaitingBg,
    WaitingForUser,
    Stalled,
    Failed,
    Idle,
}

impl RunState {
    pub const ALL: [Self; 6] = [
        Self::Running,
        Self::WaitingBg,
        Self::WaitingForUser,
        Self::Stalled,
        Self::Failed,
        Self::Idle,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::WaitingBg => "waiting_bg",
            Self::WaitingForUser => "waiting_for_user",
            Self::Stalled => "stalled",
            Self::Failed => "failed",
            Self::Idle => "idle",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Some(Self::Running),
            "waiting_bg" => Some(Self::WaitingBg),
            "waiting_for_user" | "awaiting_human" => Some(Self::WaitingForUser),
            "stalled" => Some(Self::Stalled),
            "failed" | "error" => Some(Self::Failed),
            "idle" | "completed" => Some(Self::Idle),
            _ => None,
        }
    }
}

/// Lifecycle transition events subscribable via `conversation_watch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchEvent {
    WaitingForUser,
    Stalled,
    Failed,
    Completed,
}

impl WatchEvent {
    pub const ALL: [Self; 4] = [
        Self::WaitingForUser,
        Self::Stalled,
        Self::Failed,
        Self::Completed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::WaitingForUser => "waiting_for_user",
            Self::Stalled => "stalled",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "waiting_for_user" | "awaiting_human" => Some(Self::WaitingForUser),
            "stalled" => Some(Self::Stalled),
            "failed" | "error" => Some(Self::Failed),
            "completed" | "done" | "succeeded" | "idle" => Some(Self::Completed),
            _ => None,
        }
    }

    /// Map a current snapshot `RunState` to the matching watch event when checking
    /// immediate catch-up matches upon subscription.
    pub fn from_run_state(state: RunState) -> Option<Self> {
        match state {
            RunState::WaitingForUser => Some(Self::WaitingForUser),
            RunState::Stalled => Some(Self::Stalled),
            RunState::Failed => Some(Self::Failed),
            RunState::Idle => Some(Self::Completed),
            RunState::Running | RunState::WaitingBg => None,
        }
    }
}

/// Supported actions for `conversation_intervene`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterventionAction {
    FollowUp,
    Steer,
    Answer,
    Resume,
    Stop,
    Abort,
}

impl InterventionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::Steer => "steer",
            Self::Answer => "answer",
            Self::Resume => "resume",
            Self::Stop => "stop",
            Self::Abort => "abort",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "follow_up" | "followup" | "send" => Some(Self::FollowUp),
            "steer" => Some(Self::Steer),
            "answer" | "reply" => Some(Self::Answer),
            "resume" | "continue" => Some(Self::Resume),
            "stop" => Some(Self::Stop),
            "abort" | "cancel" => Some(Self::Abort),
            _ => None,
        }
    }

    pub fn is_stop(self) -> bool {
        matches!(self, Self::Stop | Self::Abort)
    }
}

/// One pending human question extracted from either an active Turn gate
/// (`ask_human` / `ask_user_question` / `request_approval`) or a persisted
/// `request_user_decision` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestion {
    pub guidance_id: String,
    pub source: String,
    pub tool_name: String,
    pub turn_id: Option<String>,
    pub attempt_id: Option<String>,
    pub projection_revision: Option<u64>,
    pub question: String,
    pub response_type: String,
    pub options: Vec<Value>,
    pub recommendation: Option<String>,
    pub blocking: bool,
}

/// Inputs required to deterministically classify a conversation's `RunState`.
#[derive(Debug, Clone, Default)]
pub struct RunStateInputs<'a> {
    pub has_pending_question: bool,
    pub has_awaiting_stdin: bool,
    pub has_active_job: bool,
    pub has_active_bg_command: bool,
    pub has_active_subtask: bool,
    pub has_undrained_queue: bool,
    pub latest_turn_status: Option<&'a str>,
    pub latest_turn_settlement_cause: Option<&'a str>,
    pub latest_turn_ended_awaiting_human: bool,
    pub latest_job_expired: bool,
}

/// True when at least one open pending question actually blocks execution
/// (`blocking == true`). Non-blocking advisory `request_user_decision` prompts
/// stay visible in `pending_questions` without falsely trapping Leads in
/// `waiting_for_user`.
pub fn has_blocking_pending_question(questions: &[PendingQuestion]) -> bool {
    questions.iter().any(|q| q.blocking)
}

/// Extract the durable `settlement.cause` (or fallback `settlement.reason`) from
/// a Turn document, if present and non-blank.
pub fn extract_turn_settlement_cause(turn: &Value) -> Option<&str> {
    turn.pointer("/settlement/cause")
        .or_else(|| turn.pointer("/settlement/reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// True when an `"interrupted"` Turn settlement cause names an intentional
/// terminal stop (owner stop, lead hold, explicit cancellation, preemption)
/// rather than an unexpected crash, lease loss, or server restart.
pub fn is_deliberate_terminal_interrupt_cause(cause: &str) -> bool {
    matches!(
        cause.trim().to_ascii_lowercase().as_str(),
        "user_abort"
            | "attempt_stopped_by_user"
            | "send_abort_race"
            | "conversation_deleted"
            | "human_stop"
            | "superseded_by_human"
            | "superseded_by_new_task"
            | "real_message_preempts_vu"
            | "lead_hold"
            | "cancelled"
            | "canceled"
            | "control_conversation_stop"
            | "operator_stop"
            | "aborted"
    )
}

/// Returns `true` when a `sessionRole` / `subscriberRole` string names a
/// Lead or Watchdog role (`GlobalRouterL0`, `ProjectCoordinatorL1`,
/// `AttendedCoordinator`, or `Watchdog`) whose routine `Completed` watch
/// transitions must be suppressed before CAS and whose actionable watch
/// transitions route through the durable Lead Inbox.
pub fn is_lead_or_watchdog_role(raw: &str) -> bool {
    let role = raw.trim().to_ascii_lowercase();
    matches!(
        role.as_str(),
        "global_router_l0"
            | "l0"
            | "global_router"
            | "project_coordinator_l1"
            | "l1"
            | "project_coordinator"
            | "attended_project_coordinator"
            | "attended_coordinator"
            | "watchdog"
            | "watch"
            | "router_watchdog"
    ) || role.contains("watchdog")
}

/// Returns `true` when a conversation's persisted `settings` identify a Lead
/// or Watchdog conversation, including legacy watch subscribers that only carry
/// `_globalRouter`, `_routerWatchdog`, or `_coordinatorProvision`.
pub fn is_lead_or_watchdog_settings(settings: &Map<String, Value>) -> bool {
    if settings
        .get("sessionRole")
        .or_else(|| settings.get("session_role"))
        .and_then(Value::as_str)
        .is_some_and(is_lead_or_watchdog_role)
    {
        return true;
    }
    if settings.get("_globalRouter") == Some(&Value::Bool(true))
        || settings.get("_routerWatchdog") == Some(&Value::Bool(true))
        || settings.get("_watchdog") == Some(&Value::Bool(true))
    {
        return true;
    }
    settings
        .get("_coordinatorProvision")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Classify a conversation's high-SNR `RunState` with deterministic precedence:
/// `waiting_for_user` > `stalled` (orphaned/expired/undrained without runner) >
/// `waiting_bg` > `running` > `failed` > `idle`.
pub fn classify_run_state(inputs: &RunStateInputs<'_>) -> RunState {
    if inputs.has_pending_question
        || inputs.has_awaiting_stdin
        || (inputs.latest_turn_ended_awaiting_human && !inputs.has_active_job)
    {
        return RunState::WaitingForUser;
    }
    let turn_status = inputs
        .latest_turn_status
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    if inputs.has_active_job {
        if inputs.latest_job_expired {
            return RunState::Stalled;
        }
        return RunState::Running;
    }
    let deliberate_interrupt = turn_status == "interrupted"
        && inputs
            .latest_turn_settlement_cause
            .is_some_and(is_deliberate_terminal_interrupt_cause);
    if matches!(turn_status.as_str(), "running" | "pending")
        || (turn_status == "interrupted" && !deliberate_interrupt)
        || inputs.has_undrained_queue
    {
        return RunState::Stalled;
    }
    if inputs.has_active_bg_command || inputs.has_active_subtask {
        return RunState::WaitingBg;
    }
    if matches!(turn_status.as_str(), "error" | "failed") {
        return RunState::Failed;
    }
    RunState::Idle
}

/// Extract all open `ask_human` / `ask_user_question` / `request_approval` gates
/// from a Turn document's `projection.toolRounds`.
pub fn extract_turn_pending_questions(turn: &Value) -> Vec<PendingQuestion> {
    let mut out = Vec::new();
    let Some(rounds) = turn
        .pointer("/projection/toolRounds")
        .or_else(|| turn.get("toolRounds"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    let turn_id = turn
        .get("turnId")
        .or_else(|| turn.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let attempt_id = turn
        .get("currentAttemptId")
        .or_else(|| turn.get("attemptId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let projection_revision = turn.get("projectionRevision").and_then(Value::as_u64);
    for round in rounds {
        let status = round
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(status, "awaiting_human" | "pending_approval") {
            continue;
        }
        if round
            .get("guidanceAnswerCommandId")
            .is_some_and(Value::is_string)
        {
            continue;
        }
        let guidance_id = round
            .get("guidanceId")
            .or_else(|| round.get("approvalId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if guidance_id.is_empty() {
            continue;
        }
        let tool_name = round
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("ask_human")
            .to_owned();
        let question = round
            .get("guidanceQuestion")
            .or_else(|| round.get("question"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let response_type = round
            .get("guidanceType")
            .or_else(|| round.get("responseType"))
            .and_then(Value::as_str)
            .unwrap_or("free_text")
            .to_owned();
        let options = round
            .get("guidanceOptions")
            .or_else(|| round.get("options"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        out.push(PendingQuestion {
            guidance_id: guidance_id.to_owned(),
            source: "turn_gate".to_owned(),
            tool_name,
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            projection_revision,
            question,
            response_type,
            options,
            recommendation: None,
            blocking: true,
        });
    }
    out
}

/// Convert a persisted `router.proactive.questions.v1` record (`request_user_decision`)
/// into a `PendingQuestion` if its status is still `"open"`.
pub fn extract_decision_pending_question(record_value: &Value) -> Option<PendingQuestion> {
    let status = record_value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("open");
    if status != "open" {
        return None;
    }
    let guidance_id = record_value
        .get("guidanceId")
        .or_else(|| record_value.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let question = record_value
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let options = record_value
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let response_type = if options.is_empty() {
        "free_text"
    } else {
        "choice"
    }
    .to_owned();
    let turn_id = record_value
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let recommendation = record_value
        .get("recommendation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let blocking = record_value
        .get("blocking")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let tool_name = record_value
        .get("toolName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("request_user_decision")
        .to_owned();
    Some(PendingQuestion {
        guidance_id,
        source: "decision_question".to_owned(),
        tool_name,
        turn_id,
        attempt_id: None,
        projection_revision: None,
        question,
        response_type,
        options,
        recommendation,
        blocking,
    })
}

/// Detect whether a Turn has any tool round blocked in `awaiting_stdin`.
pub fn turn_has_awaiting_stdin(turn: &Value) -> bool {
    turn.pointer("/projection/toolRounds")
        .or_else(|| turn.get("toolRounds"))
        .and_then(Value::as_array)
        .is_some_and(|rounds| {
            rounds
                .iter()
                .any(|round| round.get("status").and_then(Value::as_str) == Some("awaiting_stdin"))
        })
}

/// Detect whether a settled Turn explicitly ended with `[END_TURN: awaiting_human]`
/// (via structured `settlement.endTurnReason` or legacy inline token).
pub fn turn_ended_awaiting_human(turn: &Value) -> bool {
    if turn
        .pointer("/settlement/endTurnReason")
        .and_then(Value::as_str)
        == Some("awaiting_human")
    {
        return true;
    }
    let text = turn
        .pointer("/projection/content")
        .or_else(|| turn.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    text.contains("[END_TURN: awaiting_human]")
}

/// Compute a 16-hex deterministic semantic fingerprint (`state_sig`) for one
/// conversation snapshot item. Excludes volatile wall-clock timestamps so two
/// snapshots of an unchanged conversation always return the exact same digest.
pub fn compute_state_sig(
    conv_id: &str,
    rev: Option<u64>,
    run_state: RunState,
    latest_turn_id: Option<&str>,
    latest_turn_status: Option<&str>,
    pending_questions: &[PendingQuestion],
    active_job_ids: &[String],
    active_bg_ids: &[String],
    last_error_code: Option<&str>,
) -> String {
    let mut sorted_jobs = active_job_ids.to_vec();
    sorted_jobs.sort();
    sorted_jobs.dedup();

    let mut sorted_bg = active_bg_ids.to_vec();
    sorted_bg.sort();
    sorted_bg.dedup();

    let mut sorted_qs: Vec<(&str, &str, &str)> = pending_questions
        .iter()
        .map(|q| {
            (
                q.guidance_id.as_str(),
                q.source.as_str(),
                q.question.as_str(),
            )
        })
        .collect();
    sorted_qs.sort();

    let canonical = json!({
        "conv_id": conv_id,
        "rev": rev,
        "run_state": run_state.as_str(),
        "latest_turn_id": latest_turn_id,
        "latest_turn_status": latest_turn_status,
        "pending_questions": sorted_qs,
        "active_job_ids": sorted_jobs,
        "active_bg_ids": sorted_bg,
        "last_error_code": last_error_code,
    });
    hex_prefix_16(&canonical.to_string())
}

/// Compute a 16-hex deterministic fingerprint across a batch of snapshot items.
pub fn compute_snapshot_sig(items: &[(String, String)]) -> String {
    let mut map = BTreeMap::new();
    for (conv_id, state_sig) in items {
        map.insert(conv_id.as_str(), state_sig.as_str());
    }
    hex_prefix_16(&json!(map).to_string())
}

/// Compute a 16-hex deterministic deduplication signature for a watch event delivery.
pub fn compute_transition_sig(
    target_conv_id: &str,
    event: WatchEvent,
    turn_id: Option<&str>,
    detail_key: Option<&str>,
) -> String {
    let canonical = json!({
        "target_conv_id": target_conv_id,
        "event": event.as_str(),
        "turn_id": turn_id.unwrap_or(""),
        "detail_key": detail_key.unwrap_or(""),
    });
    hex_prefix_16(&canonical.to_string())
}

/// Deterministic 16-hex SHA-256 prefix helper.
pub fn hex_prefix_16(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Directed supervision edge recorded in `EDGES_NAMESPACE` or derived from active watches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionEdge {
    pub supervisor_conv_id: String,
    /// Either a specific target conversation ID or `WATCH_WILDCARD` (`"*"`).
    pub target_conv_id: String,
}

/// Error returned when a conversation attempts to supervise itself or close a control cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisionGuardError {
    SelfControl {
        conv_id: String,
    },
    Cycle {
        caller_conv_id: String,
        target_conv_id: String,
        path: Vec<String>,
    },
}

impl SupervisionGuardError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::SelfControl { .. } => ERR_SELF_CONTROL_FORBIDDEN,
            Self::Cycle { .. } => ERR_SUPERVISION_CYCLE_FORBIDDEN,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::SelfControl { conv_id } => format!(
                "Conversation `{conv_id}` cannot control or watch itself ({ERR_SELF_CONTROL_FORBIDDEN})."
            ),
            Self::Cycle {
                caller_conv_id,
                target_conv_id,
                path,
            } => format!(
                "Refused `{caller_conv_id}` -> `{target_conv_id}`: would create a supervision cycle ({}) ({ERR_SUPERVISION_CYCLE_FORBIDDEN}).",
                path.join(" -> ")
            ),
        }
    }
}

/// Verify that adding or exercising a supervision edge `caller_conv_id -> target_conv_id`
/// preserves a strict DAG (no self-loops, no direct `B -> A` reverse control, and no
/// transitive `C -> A` loop through `A -> B -> C`).
///
/// Wildcard watch edges `(X -> "*")` mean `X` supervises every conversation `Y != X`,
/// so `Y` cannot intervene on or watch `X` while `X`'s wildcard watch is active —
/// while `Y` remains free to create or supervise its own distinct child `Z != X`.
pub fn check_supervision_dag(
    caller_conv_id: &str,
    target_conv_id: &str,
    existing_edges: &[SupervisionEdge],
) -> Result<(), SupervisionGuardError> {
    let caller = caller_conv_id.trim();
    let target = target_conv_id.trim();
    if caller.is_empty() || target.is_empty() {
        return Ok(());
    }
    if caller == target {
        return Err(SupervisionGuardError::SelfControl {
            conv_id: caller.to_owned(),
        });
    }
    if target == WATCH_WILDCARD {
        // Subscribing to wildcard `*` means `caller` will watch every other conversation `X`.
        // Reject if any conversation already supervises `caller` (directly or via wildcard).
        for edge in existing_edges {
            let sup = edge.supervisor_conv_id.trim();
            let tgt = edge.target_conv_id.trim();
            if sup.is_empty() || sup == caller {
                continue;
            }
            if tgt == caller || tgt == WATCH_WILDCARD {
                return Err(SupervisionGuardError::Cycle {
                    caller_conv_id: caller.to_owned(),
                    target_conv_id: WATCH_WILDCARD.to_owned(),
                    path: vec![caller.to_owned(), sup.to_owned(), caller.to_owned()],
                });
            }
        }
        return Ok(());
    }

    // Build concrete adjacency map plus wildcard supervisors.
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut wildcard_supervisors: HashSet<&str> = HashSet::new();
    for edge in existing_edges {
        let sup = edge.supervisor_conv_id.trim();
        let tgt = edge.target_conv_id.trim();
        if sup.is_empty() || tgt.is_empty() || sup == tgt {
            continue;
        }
        if tgt == WATCH_WILDCARD {
            wildcard_supervisors.insert(sup);
        } else {
            adj.entry(sup).or_default().push(tgt);
        }
    }

    // If `target` holds a wildcard watch (so `target -> caller` already holds), refuse immediately.
    if wildcard_supervisors.contains(target) {
        return Err(SupervisionGuardError::Cycle {
            caller_conv_id: caller.to_owned(),
            target_conv_id: target.to_owned(),
            path: vec![caller.to_owned(), target.to_owned(), caller.to_owned()],
        });
    }

    // BFS from `target`: if `caller` is reachable through existing edges (or via a
    // reachable node that holds a wildcard watch), adding `caller -> target` closes a cycle.
    let mut visited: HashSet<&str> = HashSet::new();
    let mut parent: HashMap<&str, &str> = HashMap::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    visited.insert(target);
    queue.push_back(target);

    while let Some(node) = queue.pop_front() {
        if wildcard_supervisors.contains(node) && node != caller {
            let mut path = reconstruct_path(target, node, &parent);
            path.insert(0, caller.to_owned());
            path.push(caller.to_owned());
            return Err(SupervisionGuardError::Cycle {
                caller_conv_id: caller.to_owned(),
                target_conv_id: target.to_owned(),
                path,
            });
        }
        if let Some(neighbors) = adj.get(node) {
            for &next in neighbors {
                if next == caller {
                    let mut path = reconstruct_path(target, node, &parent);
                    path.insert(0, caller.to_owned());
                    path.push(caller.to_owned());
                    return Err(SupervisionGuardError::Cycle {
                        caller_conv_id: caller.to_owned(),
                        target_conv_id: target.to_owned(),
                        path,
                    });
                }
                if visited.insert(next) {
                    parent.insert(next, node);
                    queue.push_back(next);
                }
            }
        }
    }
    Ok(())
}

fn reconstruct_path(start: &str, end: &str, parent: &HashMap<&str, &str>) -> Vec<String> {
    let mut rev = vec![end.to_owned()];
    let mut cur = end;
    while cur != start {
        if let Some(&prev) = parent.get(cur) {
            rev.push(prev.to_owned());
            cur = prev;
        } else {
            break;
        }
    }
    rev.reverse();
    rev
}

/// Key in `EDGES_NAMESPACE` for one directed supervision edge.
pub fn supervision_edge_key(owner: u64, supervisor_conv_id: &str, target_conv_id: &str) -> String {
    format!("{owner}:{supervisor_conv_id}:{target_conv_id}")
}

/// Key in `WATCH_NAMESPACE` for one watch subscription.
pub fn watch_record_key(owner: u64, watch_id: &str) -> String {
    format!("{owner}:{watch_id}")
}

/// Key in `AUDIT_NAMESPACE` for one supervision audit record.
pub fn audit_record_key(owner: u64, at_ms: u64, audit_id: &str) -> String {
    format!("{owner}:{at_ms:016}:{audit_id}")
}

/// Compact excerpt helper preserving UTF-8 char boundaries for summaries.
pub fn excerpt_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars || max_chars == 0 {
        return trimmed.to_owned();
    }
    let head: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{head}…")
}

/// Summarize one Turn's tool rounds into a low-token array for `conversation_tail`.
pub fn summarize_turn_tools(turn: &Value, include_tool_details: bool) -> Vec<Value> {
    let Some(rounds) = turn
        .pointer("/projection/toolRounds")
        .or_else(|| turn.get("toolRounds"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    rounds
        .iter()
        .map(|round| {
            let name = round
                .get("toolName")
                .or_else(|| round.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let status = round
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("done");
            let is_error = round
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(status == "error" || status == "failed");
            let mut item = json!({
                "name": name,
                "status": status,
                "is_error": is_error,
            });
            if let Some(gid) = round
                .get("guidanceId")
                .or_else(|| round.get("approvalId"))
                .and_then(Value::as_str)
            {
                item["guidance_id"] = json!(gid);
            }
            if let Some(q) = round.get("guidanceQuestion").and_then(Value::as_str) {
                item["question"] = json!(q);
            }
            if include_tool_details {
                if let Some(summary) = round
                    .get("summary")
                    .or_else(|| round.get("toolContent"))
                    .and_then(Value::as_str)
                {
                    item["summary"] = json!(excerpt_text(summary, 500));
                }
            }
            item
        })
        .collect()
}

/// Parse a comma-separated list of `RunState` filter values.
pub fn parse_state_filters(raw: &str) -> Result<BTreeSet<RunState>, String> {
    let mut set = BTreeSet::new();
    for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some(state) = RunState::parse(token) else {
            return Err(format!(
                "invalid run_state filter `{token}`; expected one of running, waiting_bg, waiting_for_user, stalled, failed, idle"
            ));
        };
        set.insert(state);
    }
    Ok(set)
}

/// Parse a list of `WatchEvent` names; defaults to all 4 events when empty/omitted.
pub fn parse_watch_events(raw: Option<&[String]>) -> Result<Vec<WatchEvent>, String> {
    let Some(items) = raw.filter(|list| !list.is_empty()) else {
        return Ok(WatchEvent::ALL.to_vec());
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for token in items {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(ev) = WatchEvent::parse(trimmed) else {
            return Err(format!(
                "invalid watch event `{trimmed}`; expected one of waiting_for_user, stalled, failed, completed"
            ));
        };
        if seen.insert(ev) {
            out.push(ev);
        }
    }
    if out.is_empty() {
        return Ok(WatchEvent::ALL.to_vec());
    }
    Ok(out)
}

/// Unified default `max_tokens` ceiling shared by `AgentRunner` (`tofu run`),
/// `/api/v4/agent/run`, and headless `/api/v4/conversations` turns (replaces
/// the legacy 4096 fallback that truncated reasoning/coding replies).
pub const DEFAULT_HEADLESS_MAX_TOKENS: u64 = 16_384;

/// Default `ToolProfile` for headless workspace conversations created through
/// `/api/v4/conversations` or `conversation_create` (converged with `AgentRunner`).
pub const DEFAULT_HEADLESS_TOOL_PROFILE: &str = "minimal";

fn first_non_empty_str<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_positive_u64(map: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_u64))
        .filter(|&v| v > 0)
}

fn first_finite_f64(map: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_f64))
        .filter(|v| v.is_finite())
}

fn first_bool(map: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_bool))
}

fn first_non_null<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| map.get(*k))
        .filter(|v| !v.is_null())
}

fn copy_normalized_turn_fields(src: &Map<String, Value>, dst: &mut Map<String, Value>) {
    if let Some(proj) = first_non_empty_str(src, &["projectPath", "project_path", "workspace"]) {
        dst.insert("projectPath".into(), Value::String(proj.to_owned()));
    }
    if let Some(role) = first_non_empty_str(src, &["sessionRole", "session_role"]) {
        dst.insert("sessionRole".into(), Value::String(role.to_owned()));
    }
    if let Some(profile) = first_non_empty_str(src, &["toolProfile", "tool_profile", "profile"]) {
        dst.insert("toolProfile".into(), Value::String(profile.to_owned()));
    }
    if let Some(surface) = first_non_empty_str(
        src,
        &[
            "presentationSurface",
            "presentation_surface",
            "surfaceProfile",
            "surface_profile",
        ],
    ) {
        dst.insert(
            "presentationSurface".into(),
            Value::String(surface.to_owned()),
        );
    }
    if let Some(sys) = first_non_empty_str(src, &["systemPrompt", "system_prompt"]) {
        dst.insert("systemPrompt".into(), Value::String(sys.to_owned()));
    }
    if let Some(mode) = first_non_empty_str(src, &["systemPromptMode", "system_prompt_mode"]) {
        dst.insert("systemPromptMode".into(), Value::String(mode.to_owned()));
    }
    if let Some(disabled) = first_non_null(src, &["disabledTools", "disabled_tools"]) {
        if disabled.is_array() {
            dst.insert("disabledTools".into(), disabled.clone());
        }
    }
    if let Some(effort) = first_non_empty_str(src, &["reasoningEffort", "reasoning_effort"]) {
        dst.insert("reasoningEffort".into(), Value::String(effort.to_owned()));
    }
    if let Some(depth) = first_non_empty_str(src, &["thinkingDepth", "thinking_depth"]) {
        dst.insert("thinkingDepth".into(), Value::String(depth.to_owned()));
    }
    if let Some(en) = first_bool(
        src,
        &[
            "thinkingEnabled",
            "thinking_enabled",
            "reasoningEnabled",
            "reasoning_enabled",
        ],
    ) {
        dst.insert("thinkingEnabled".into(), Value::Bool(en));
    }
    if let Some(reasoning) = src.get("reasoning").filter(|v| v.is_object()) {
        dst.insert("reasoning".into(), reasoning.clone());
    }
    if let Some(mt) = first_positive_u64(src, &["maxTokens", "max_tokens"]) {
        dst.insert("maxTokens".into(), json!(mt));
    }
    if let Some(temp) = first_finite_f64(src, &["temperature"]) {
        dst.insert("temperature".into(), json!(temp));
    }
    if let Some(cw) = first_positive_u64(src, &["contextWindow", "context_window"]) {
        dst.insert("contextWindow".into(), json!(cw));
    }
    if let Some(mem) = first_bool(src, &["memoryEnabled", "memory_enabled"]) {
        dst.insert("memoryEnabled".into(), Value::Bool(mem));
    }
    if let Some(hg) = first_bool(src, &["humanGuidanceEnabled", "human_guidance_enabled"]) {
        dst.insert("humanGuidanceEnabled".into(), Value::Bool(hg));
    }
    if let Some(ce) = first_bool(src, &["codeExecEnabled", "code_exec_enabled"]) {
        dst.insert("codeExecEnabled".into(), Value::Bool(ce));
    }
    if let Some(aa) = first_bool(src, &["autoApply", "auto_apply"]) {
        dst.insert("autoApply".into(), Value::Bool(aa));
    }
}

/// Normalize persisted conversation settings for a headless conversation
/// created via `POST /api/v4/conversations` or `conversation_create`,
/// converging default surface, `ToolProfile`, and `maxTokens` onto the single
/// `AgentRunner` contract so headless API sessions never degrade to 0 B system
/// prompts, 28 eager tools, or `max_tokens: 4096`.
pub fn normalize_headless_conversation_settings(
    raw: &Map<String, Value>,
    project_path: Option<&str>,
    model: Option<&str>,
) -> Map<String, Value> {
    let mut settings = Map::new();
    if let Some(nested) = raw.get("settings").and_then(Value::as_object) {
        copy_normalized_turn_fields(nested, &mut settings);
    }
    copy_normalized_turn_fields(raw, &mut settings);
    if let Some(p) = project_path.map(str::trim).filter(|s| !s.is_empty()) {
        settings.insert("projectPath".into(), Value::String(p.to_owned()));
    }
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        settings.insert("model".into(), Value::String(m.to_owned()));
    }

    let has_role = settings
        .get("sessionRole")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_workspace = settings
        .get("projectPath")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    if !has_role {
        settings
            .entry("presentationSurface".to_owned())
            .or_insert_with(|| Value::String("headless".to_owned()));
        settings
            .entry("maxTokens".to_owned())
            .or_insert_with(|| json!(DEFAULT_HEADLESS_MAX_TOKENS));
        if has_workspace {
            settings
                .entry("toolProfile".to_owned())
                .or_insert_with(|| Value::String(DEFAULT_HEADLESS_TOOL_PROFILE.to_owned()));
            settings
                .entry("humanGuidanceEnabled".to_owned())
                .or_insert(Value::Bool(false));
            settings
                .entry("memoryEnabled".to_owned())
                .or_insert(Value::Bool(false));
        }
    }
    settings
}

/// Apply all persisted conversation settings (and optional per-call overrides)
/// into a Turn execution config map (`turn.create_pair` / `queue.enqueue`),
/// preserving `toolProfile`, `presentationSurface`, `systemPrompt`,
/// `disabledTools`, `reasoningEffort`, `thinkingDepth`, `maxTokens`,
/// `temperature`, and `contextWindow` across follow-up / steer / resume /
/// answer turns.
pub fn apply_persisted_turn_settings(
    cfg: &mut Map<String, Value>,
    settings: &Map<String, Value>,
    overrides: Option<&Map<String, Value>>,
) {
    copy_normalized_turn_fields(settings, cfg);
    if let Some(ov) = overrides {
        copy_normalized_turn_fields(ov, cfg);
    }
    if let Some(proj) = cfg
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    {
        cfg.insert("workspace".into(), Value::String(proj));
    }
    let is_headless = cfg
        .get("presentationSurface")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("headless"))
        || cfg
            .get("toolProfile")
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "minimal" | "coding"));
    if is_headless && !cfg.contains_key("maxTokens") {
        cfg.insert("maxTokens".into(), json!(DEFAULT_HEADLESS_MAX_TOKENS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_state_classification_follows_deterministic_precedence() {
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_pending_question: true,
                has_active_job: true,
                ..Default::default()
            }),
            RunState::WaitingForUser
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: true,
                latest_job_expired: true,
                ..Default::default()
            }),
            RunState::Stalled
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: false,
                latest_turn_status: Some("running"),
                ..Default::default()
            }),
            RunState::Stalled
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: false,
                has_active_bg_command: true,
                latest_turn_status: Some("done"),
                ..Default::default()
            }),
            RunState::WaitingBg
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: true,
                ..Default::default()
            }),
            RunState::Running
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                latest_turn_status: Some("error"),
                ..Default::default()
            }),
            RunState::Failed
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                latest_turn_status: Some("done"),
                ..Default::default()
            }),
            RunState::Idle
        );
    }

    #[test]
    fn non_blocking_questions_and_deliberate_user_cancels_do_not_misclassify_state() {
        let non_blocking_q = extract_decision_pending_question(&json!({
            "guidanceId": "hg_nb_1",
            "status": "open",
            "blocking": false,
            "question": "Advisory question while work continues",
            "options": [{"id": "a", "label": "A"}],
        }))
        .expect("open decision question");
        assert!(!non_blocking_q.blocking);
        assert!(!has_blocking_pending_question(std::slice::from_ref(
            &non_blocking_q
        )));
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_pending_question: has_blocking_pending_question(&[non_blocking_q]),
                has_active_job: false,
                latest_turn_status: Some("done"),
                ..Default::default()
            }),
            RunState::Idle
        );

        // Deliberate user/lead cancellation is terminal (Idle), whereas server_restart is Stalled.
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: false,
                latest_turn_status: Some("interrupted"),
                latest_turn_settlement_cause: Some("user_abort"),
                ..Default::default()
            }),
            RunState::Idle
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: false,
                latest_turn_status: Some("interrupted"),
                latest_turn_settlement_cause: Some("lead_hold"),
                ..Default::default()
            }),
            RunState::Idle
        );
        assert_eq!(
            classify_run_state(&RunStateInputs {
                has_active_job: false,
                latest_turn_status: Some("interrupted"),
                latest_turn_settlement_cause: Some("server_restart"),
                ..Default::default()
            }),
            RunState::Stalled
        );
    }

    #[test]
    fn state_sig_is_stable_across_calls_and_changes_on_question_or_state() {
        let q = PendingQuestion {
            guidance_id: "hg_1".into(),
            source: "turn_gate".into(),
            tool_name: "ask_human".into(),
            turn_id: Some("t1".into()),
            attempt_id: Some("a1".into()),
            projection_revision: Some(2),
            question: "Which target?".into(),
            response_type: "choice".into(),
            options: vec![json!({"id": "1", "label": "A"})],
            recommendation: None,
            blocking: true,
        };
        let s1 = compute_state_sig(
            "conv-b",
            Some(5),
            RunState::WaitingForUser,
            Some("t1"),
            Some("running"),
            std::slice::from_ref(&q),
            &["job-1".into()],
            &[],
            None,
        );
        let s2 = compute_state_sig(
            "conv-b",
            Some(5),
            RunState::WaitingForUser,
            Some("t1"),
            Some("running"),
            std::slice::from_ref(&q),
            &["job-1".into()],
            &[],
            None,
        );
        let s3 = compute_state_sig(
            "conv-b",
            Some(6),
            RunState::Running,
            Some("t1"),
            Some("running"),
            &[],
            &["job-1".into()],
            &[],
            None,
        );
        assert_eq!(s1, s2);
        assert_ne!(s1, s3);
    }

    #[test]
    fn supervision_dag_rejects_self_control_direct_and_transitive_cycles() {
        assert_eq!(
            check_supervision_dag("conv-a", "conv-a", &[]).unwrap_err(),
            SupervisionGuardError::SelfControl {
                conv_id: "conv-a".into()
            }
        );

        let edges = vec![
            SupervisionEdge {
                supervisor_conv_id: "conv-a".into(),
                target_conv_id: "conv-b".into(),
            },
            SupervisionEdge {
                supervisor_conv_id: "conv-b".into(),
                target_conv_id: "conv-c".into(),
            },
        ];
        // Valid DAG directions remain allowed.
        assert!(check_supervision_dag("conv-a", "conv-b", &edges).is_ok());
        assert!(check_supervision_dag("conv-a", "conv-c", &edges).is_ok());
        assert!(check_supervision_dag("conv-c", "conv-d", &edges).is_ok());

        // Direct reverse cycle B -> A refused.
        let err = check_supervision_dag("conv-b", "conv-a", &edges).unwrap_err();
        assert_eq!(err.code(), ERR_SUPERVISION_CYCLE_FORBIDDEN);

        // Transitive reverse cycle C -> A refused with path.
        let err = check_supervision_dag("conv-c", "conv-a", &edges).unwrap_err();
        assert_eq!(err.code(), ERR_SUPERVISION_CYCLE_FORBIDDEN);
        if let SupervisionGuardError::Cycle { path, .. } = err {
            assert_eq!(path, vec!["conv-c", "conv-a", "conv-b", "conv-c"]);
        } else {
            panic!("expected cycle error");
        }

        // Wildcard watch A -> * blocks B -> A but permits B -> C.
        let wild = vec![SupervisionEdge {
            supervisor_conv_id: "conv-a".into(),
            target_conv_id: "*".into(),
        }];
        assert!(check_supervision_dag("conv-b", "conv-c", &wild).is_ok());
        assert_eq!(
            check_supervision_dag("conv-b", "conv-a", &wild)
                .unwrap_err()
                .code(),
            ERR_SUPERVISION_CYCLE_FORBIDDEN
        );
    }

    #[test]
    fn extracts_pending_turn_gate_and_decision_questions() {
        let turn = json!({
            "turnId": "t-42",
            "currentAttemptId": "a-9",
            "projectionRevision": 4,
            "projection": {
                "toolRounds": [
                    {
                        "toolName": "ask_human",
                        "status": "awaiting_human",
                        "guidanceId": "hg_abc",
                        "guidanceQuestion": "Use Rust or Go?",
                        "guidanceType": "choice",
                        "guidanceOptions": [{"id": "1", "label": "Rust"}, {"id": "2", "label": "Go"}]
                    },
                    {
                        "toolName": "ask_human",
                        "status": "awaiting_human",
                        "guidanceId": "hg_done",
                        "guidanceQuestion": "Already answered",
                        "guidanceAnswerCommandId": "cmd-1"
                    }
                ]
            }
        });
        let qs = extract_turn_pending_questions(&turn);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].guidance_id, "hg_abc");
        assert_eq!(qs[0].question, "Use Rust or Go?");
        assert_eq!(qs[0].options.len(), 2);
        assert_eq!(qs[0].projection_revision, Some(4));

        let open_dec = json!({
            "guidanceId": "hg_dec1",
            "question": "Approve rollout?",
            "options": [{"id": "yes", "label": "Yes"}],
            "recommendation": "Yes",
            "blocking": true,
            "status": "open"
        });
        let dq = extract_decision_pending_question(&open_dec).expect("open decision");
        assert_eq!(dq.source, "decision_question");
        assert_eq!(dq.guidance_id, "hg_dec1");
        assert!(extract_decision_pending_question(&json!({
            "guidanceId": "hg_dec2",
            "status": "answered"
        }))
        .is_none());
    }

    #[test]
    fn lead_or_watchdog_role_and_settings_classifiers_cover_modern_and_legacy_records() {
        for role in [
            "global_router_l0",
            "L0",
            "global_router",
            "project_coordinator_l1",
            "l1",
            "project_coordinator",
            "attended_project_coordinator",
            "attended_coordinator",
            "watchdog",
            "router_watchdog",
            "watch",
        ] {
            assert!(
                is_lead_or_watchdog_role(role),
                "expected lead/watchdog: {role}"
            );
        }
        for role in ["unspecified", "", "task_worker_l2", "user"] {
            assert!(
                !is_lead_or_watchdog_role(role),
                "did not expect lead/watchdog: {role}"
            );
        }

        assert!(is_lead_or_watchdog_settings(
            json!({"_globalRouter": true}).as_object().unwrap()
        ));
        assert!(is_lead_or_watchdog_settings(
            json!({"_routerWatchdog": true}).as_object().unwrap()
        ));
        assert!(is_lead_or_watchdog_settings(
            json!({"_coordinatorProvision": "proj-1"})
                .as_object()
                .unwrap()
        ));
        assert!(is_lead_or_watchdog_settings(
            json!({"sessionRole": "project_coordinator_l1"})
                .as_object()
                .unwrap()
        ));
        assert!(!is_lead_or_watchdog_settings(
            json!({"sessionRole": "unspecified", "model": "gpt-5"})
                .as_object()
                .unwrap()
        ));
    }

    #[test]
    fn turn_ended_awaiting_human_recognizes_structured_settlement_and_legacy_token() {
        assert!(turn_ended_awaiting_human(&json!({
            "settlement": {"outcome": "completed", "endTurnReason": "awaiting_human"},
            "projection": {"content": "Please pick option A or B."}
        })));
        assert!(!turn_ended_awaiting_human(&json!({
            "settlement": {"outcome": "completed", "endTurnReason": "done"},
            "projection": {"content": "Finished."}
        })));
        assert!(turn_ended_awaiting_human(&json!({
            "settlement": {"outcome": "completed"},
            "projection": {"content": "Waiting.\n\n[END_TURN: awaiting_human]"}
        })));
    }

    #[test]
    fn headless_conversation_settings_default_to_agent_runner_and_survive_intervene() {
        let raw_create = json!({
            "title": "tb41-arm-b",
            "project_path": "/tmp/ws",
            "model": "deepseek-v4.1-flash",
            "reasoning_effort": "low"
        });
        let settings = normalize_headless_conversation_settings(
            raw_create.as_object().unwrap(),
            Some("/tmp/ws"),
            Some("deepseek-v4.1-flash"),
        );
        assert_eq!(
            settings.get("presentationSurface"),
            Some(&json!("headless"))
        );
        assert_eq!(settings.get("toolProfile"), Some(&json!("minimal")));
        assert_eq!(settings.get("maxTokens"), Some(&json!(16_384)));
        assert_eq!(settings.get("reasoningEffort"), Some(&json!("low")));
        assert_eq!(settings.get("humanGuidanceEnabled"), Some(&json!(false)));
        assert_eq!(settings.get("memoryEnabled"), Some(&json!(false)));

        let mut follow_cfg = Map::new();
        follow_cfg.insert("model".into(), json!("deepseek-v4.1-flash"));
        let overrides = json!({ "max_tokens": 32768 });
        apply_persisted_turn_settings(&mut follow_cfg, &settings, overrides.as_object());
        assert_eq!(follow_cfg.get("workspace"), Some(&json!("/tmp/ws")));
        assert_eq!(follow_cfg.get("toolProfile"), Some(&json!("minimal")));
        assert_eq!(follow_cfg.get("reasoningEffort"), Some(&json!("low")));
        assert_eq!(follow_cfg.get("maxTokens"), Some(&json!(32768)));
    }
}
