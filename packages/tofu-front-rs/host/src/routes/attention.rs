//! Unified owner-scoped Attention Center API:
//! - `GET` / `HEAD` `/api/v4/attention`
//! - `POST` `/api/v4/attention/act`
//!
//! Aggregates every active item requiring owner attention directly from its
//! canonical storage/runtime authority without duplicating state or creating a
//! second state machine:
//! - Live blocking Turn gates (`ask_human`, `request_approval`, `write_approval`,
//!   `stdin_request`) across ALL active owner conversations (ordinary chats,
//!   Workers, and Coordinators)
//! - Persisted open `request_user_decision` records (`router.proactive.questions.v1`),
//!   including legacy records without a `turnId`
//! - Coordinator task-board `owner_decision` (deduplicated/merged onto its live
//!   question), `owner_action` (structured external owner prerequisite), and
//!   `dangling_decision` rows (`project.coordinator.progress.v1`)
//! - Overdue Coordinator commitments (`commitments` with `state == "open"` and `dueAt < now`)
//! - Unread Coordinator `blocked`, `decision`, and `delivery` reports
//! - Live DAG redline decisions (`project.dispatch` snapshots)
//! - Pending server lifecycle approvals (`data/lifecycle_approvals.json`, admin scope only)
//! - Pending channel outbox drafts (`channels.v1`, `state == "draft"`)
//! - Open durable owner-attention records (`router.owner.attention.v1`,
//!   e.g. `board_terminal_without_delivery`)
//!
//! `POST /api/v4/attention/act` is a thin, owner-scoped, audited facade that
//! delegates every inline action straight to its existing canonical route
//! handler and emits an `attention.changed` PushHub invalidation frame.

use crate::auth::AuthContext;
use crate::project_dispatch_service::{self, live_redline_decisions};
use crate::routes::{
    channels, config_surface, conversations, is_strict_int, normalize_project_path, now_millis,
    now_seconds, parse_json_body, project_workspace, projects, require_owner_id, router,
    sha256_hex, v4_bad_request, v4_conditional_read_response, v4_conflict, v4_forbidden,
    v4_internal_error, v4_json_response, v4_not_found, v4_problem_with_code,
    v4_service_unavailable, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use futures_util::future::join_all;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;
use std::process::Command;
use tofu_contracts::conversation_supervision::{extract_turn_pending_questions, PendingQuestion};
use tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
use tofu_turn_lifecycle::progress::{classify_pending_wait_kind, PendingWaitKind};
use tofu_turn_lifecycle::task_history::plan_transition_in_memory;

const ATTENTION_PATH: &str = "/api/v4/attention";
const ATTENTION_ACT_PATH: &str = "/api/v4/attention/act";
const CHANNELS_NAMESPACE: &str = "channels.v1";
const LEAD_INBOX_NAMESPACE: &str = "lead.inbox.v1";
const WATCHDOG_SIGNALS_NAMESPACE: &str = "watchdog.signals.v1";
const WATCHDOG_OPEN_SIGNALS_NAMESPACE: &str = "router.watchdog.open.v1";

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == ATTENTION_ACT_PATH
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == ATTENTION_PATH && matches!(*method, Method::GET | Method::HEAD) {
        return Some(
            handle_attention_read(routes, method, path, headers, principal, request_id).await,
        );
    }
    if path == ATTENTION_ACT_PATH && *method == Method::POST {
        return Some(
            handle_attention_act(
                routes, method, path, headers, body, peer_ip, principal, request_id,
            )
            .await,
        );
    }
    None
}

fn require_conversations_owner(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Box<Response<BoxBody>>> {
    let Some(ctx) = principal else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    let Some(owner) = require_owner_id(principal) else {
        return Err(Box::new(v4_unauthorized(method, path, request_id)));
    };
    if !ctx.has_scope("conversations") {
        return Err(Box::new(v4_forbidden(
            method,
            "conversations scope required",
            path,
            request_id,
        )));
    }
    Ok(owner)
}

fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn path_basename(path: &str) -> String {
    let trimmed = normalize_project_path(path);
    trimmed
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(&trimmed)
        .to_owned()
}

fn conversation_title_from_doc(doc: &Value) -> Option<String> {
    let obj = doc.as_object()?;
    let title = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("title"))
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(title.to_owned())
}

fn translated_text(translation: Option<&Value>, source: &str) -> String {
    if source.is_empty() {
        return String::new();
    }
    if let Some(texts) = translation
        .and_then(|t| t.get("texts"))
        .and_then(Value::as_array)
    {
        for entry in texts {
            if entry.get("source").and_then(Value::as_str) == Some(source) {
                if let Some(t) = entry.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        return t.to_owned();
                    }
                }
            }
        }
    }
    source.to_owned()
}

fn tier_rank(tier: &str) -> u8 {
    match tier {
        "blocking_gate" => 0,
        "decision" => 1,
        "owner_action" => 2,
        "exception" => 3,
        "deliverable" => 4,
        _ => 5,
    }
}

fn is_active_job_for_owner(job: &Value, owner: i64) -> Option<String> {
    let job_owner = job
        .get("userId")
        .or_else(|| job.get("user_id"))
        .and_then(is_strict_int);
    if job_owner.is_some_and(|u| u != owner) {
        return None;
    }
    let status = job
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running")
        .to_ascii_lowercase();
    if matches!(
        status.as_str(),
        "completed" | "failed" | "cancelled" | "aborted" | "done"
    ) {
        return None;
    }
    job.get("conversationId")
        .or_else(|| job.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

struct LiveTurnGates {
    questions: Vec<(String, String, i64, PendingQuestion)>,
    write_approvals: Vec<Value>,
    stdin_requests: Vec<Value>,
}

fn extract_live_gates_from_snapshot(conv_id: &str, snapshot: &Value, out: &mut LiveTurnGates) {
    let turns = snapshot
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for turn in turns {
        let turn_id = turn
            .get("turnId")
            .or_else(|| turn.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let ordinal = turn.get("ordinal").and_then(is_strict_int).unwrap_or(0);
        let turn_created_at = turn
            .get("createdAt")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let turn_status = turn
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let turn_is_live = matches!(
            turn_status.as_str(),
            "running" | "streaming" | "pending" | "queued" | "in_progress" | ""
        );

        for q in extract_turn_pending_questions(turn) {
            out.questions
                .push((conv_id.to_owned(), turn_id.to_owned(), ordinal, q));
        }

        if !turn_is_live {
            continue;
        }
        let rounds = turn
            .pointer("/projection/toolRounds")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for round in rounds {
            let Some(ro) = round.as_object() else {
                continue;
            };
            let st = ro.get("status").and_then(Value::as_str).unwrap_or("");
            if st == "pending_approval" {
                let approval_id = ro
                    .get("approvalId")
                    .or_else(|| ro.get("guidanceId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !approval_id.is_empty() {
                    let question = ro
                        .get("guidanceQuestion")
                        .or_else(|| ro.get("detail"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("Approve pending write/tool action");
                    let tool_name = ro.get("toolName").and_then(Value::as_str).unwrap_or("");
                    out.write_approvals.push(json!({
                        "conversationId": conv_id,
                        "turnId": turn_id,
                        "ordinal": ordinal,
                        "approvalId": approval_id,
                        "toolName": tool_name,
                        "detail": question,
                        "createdAt": turn_created_at,
                    }));
                }
            } else if st == "awaiting_stdin" {
                let stdin_id = ro
                    .get("stdinId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if !stdin_id.is_empty() {
                    let prompt = ro
                        .get("stdinPrompt")
                        .or_else(|| ro.get("prompt"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("Subprocess is waiting for stdin input");
                    let tool_name = ro
                        .get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or("run_command");
                    out.stdin_requests.push(json!({
                        "conversationId": conv_id,
                        "turnId": turn_id,
                        "ordinal": ordinal,
                        "stdinId": stdin_id,
                        "toolName": tool_name,
                        "prompt": prompt,
                        "createdAt": turn_created_at,
                    }));
                }
            }
        }
    }
}

#[derive(Default)]
struct LeadBoardMetrics {
    owner_decision: usize,
    owner_action: usize,
    external_resource: usize,
    ready_to_dispatch: usize,
    orphaned_dispatch: usize,
    dangling_decision: usize,
    dirty_checkout_blocker: bool,
}

fn worker_assignment_is_archived_or_reviewed(doc: &Map<String, Value>) -> bool {
    if doc
        .get("archivedByOwnerAt")
        .and_then(is_strict_int)
        .is_some_and(|v| v > 0)
        || doc.get("archivedByOwnerAt").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if let Some(decision) = doc
        .get("review")
        .and_then(Value::as_object)
        .and_then(|r| r.get("decision"))
        .and_then(Value::as_str)
    {
        if matches!(decision, "accept" | "dismiss" | "archived") {
            return true;
        }
    }
    let review_status = doc
        .get("review_status")
        .or_else(|| doc.get("reviewStatus"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        review_status.as_str(),
        "accepted" | "landed" | "dismissed" | "archived" | "superseded"
    )
}

fn extract_worker_error_summary(doc: &Map<String, Value>) -> String {
    for key in [
        "errorSummary",
        "error_summary",
        "error",
        "last_error",
        "lastError",
        "failure_reason",
        "failureReason",
        "settlement_error",
        "merge_error",
        "status_reason",
        "errorMessage",
        "error_message",
    ] {
        if let Some(s) = doc
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return first_non_empty_line(s);
        }
    }
    String::new()
}

fn canonical_worker_error_class(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "workspace_readonly" => Some("workspace_readonly"),
        "workspace_missing" => Some("workspace_missing"),
        "external_runtime" => Some("external_runtime"),
        "rate_limit" => Some("rate_limit"),
        "empty_settlement" => Some("empty_settlement"),
        "merge_failed" => Some("merge_failed"),
        "tool_error" => Some("tool_error"),
        "restarted" => Some("restarted"),
        "unknown" => Some("unknown"),
        _ => None,
    }
}

fn classify_worker_error_class(doc: &Map<String, Value>, error_summary: &str) -> &'static str {
    if let Some(explicit) = doc
        .get("errorClass")
        .or_else(|| doc.get("error_class"))
        .and_then(Value::as_str)
        .and_then(canonical_worker_error_class)
    {
        return explicit;
    }
    let mut combined = error_summary.to_ascii_lowercase();
    for key in [
        "error",
        "last_error",
        "failure_reason",
        "settlement_error",
        "merge_error",
        "status_reason",
    ] {
        if let Some(s) = doc.get(key).and_then(Value::as_str) {
            combined.push(' ');
            combined.push_str(&s.to_ascii_lowercase());
        }
    }
    if combined.contains("workspace_readonly")
        || combined.contains("read-only")
        || combined.contains("readonly")
        || combined.contains("read_only")
        || combined.contains("cannot write")
        || combined.contains("permission denied")
    {
        return "workspace_readonly";
    }
    if combined.contains("workspace_missing")
        || combined.contains("no such file or directory")
        || combined.contains("worktree missing")
        || combined.contains("workspace does not exist")
        || combined.contains("workspace path is not available")
        || combined.contains("missing workspace")
    {
        return "workspace_missing";
    }
    if combined.contains("merge_failed")
        || combined.contains("local edits overlap")
        || combined.contains("merge conflict")
        || combined.contains("landing refused")
        || combined.contains("checkout conflict")
        || combined.contains("cannot land")
        || combined.contains("dirty checkout")
    {
        return "merge_failed";
    }
    if combined.contains("rate_limit")
        || combined.contains("rate limit")
        || combined.contains("429")
        || combined.contains("too many requests")
        || combined.contains("quota")
        || combined.contains("resource_exhausted")
    {
        return "rate_limit";
    }
    if combined.contains("empty_settlement")
        || combined.contains("empty settlement")
        || combined.contains("empty response")
        || combined.contains("settled with no output")
        || combined.contains("0 rounds")
    {
        return "empty_settlement";
    }
    if combined.contains("external_runtime")
        || combined.contains("external runtime")
        || combined.contains("antigravity")
        || combined.contains("opencode")
        || combined.contains("acp")
        || combined.contains("codex cli")
        || combined.contains("claude code")
    {
        return "external_runtime";
    }
    if combined.contains("restarted")
        || combined.contains("server restart")
        || combined.contains("interrupted by restart")
        || combined.contains("sigterm")
        || combined.contains("orphaned")
        || combined.contains("process exited")
    {
        return "restarted";
    }
    if combined.contains("tool_error")
        || combined.contains("tool failed")
        || combined.contains("tool execution")
        || combined.contains("command failed")
        || combined.contains("exit status")
    {
        return "tool_error";
    }
    "unknown"
}

fn extract_worker_updated_at_ms(doc: &Map<String, Value>) -> i64 {
    for key in [
        "updatedAtMs",
        "updated_at_ms",
        "settled_at_ms",
        "failed_at_ms",
        "createdAtMs",
        "created_at_ms",
    ] {
        if let Some(ms) = doc.get(key).and_then(is_strict_int) {
            return ms.max(0);
        }
    }
    for key in ["updatedAt", "updated_at", "createdAt", "created_at"] {
        if let Some(val) = doc.get(key) {
            if let Some(ms) = is_strict_int(val) {
                return ms.max(0);
            }
            if let Ok(ms) = tofu_turn_lifecycle::commitments::due_ms(val) {
                return ms.max(0);
            }
        }
    }
    0
}

fn count_lead_inbox_unread(rows: &[Value], owner: i64) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let owner_prefix = format!("{owner}:");
    for row in rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let row_owner = val
            .get("owner")
            .or_else(|| val.get("user_id"))
            .or_else(|| val.get("userId"))
            .and_then(is_strict_int);
        if row_owner.is_some_and(|u| u != owner) {
            continue;
        }
        let is_read = router::json_truthy(val.get("readAt"))
            || router::json_truthy(val.get("readAtMs"))
            || router::json_truthy(val.get("ackedAt"))
            || router::json_truthy(val.get("ackedAtMs"))
            || router::json_truthy(val.get("consumedAt"))
            || router::json_truthy(val.get("consumedAtMs"))
            || val
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| !matches!(s, "unread" | "open" | "pending" | "queued"));
        if is_read {
            continue;
        }
        let conv_id = val
            .get("coordinatorId")
            .or_else(|| val.get("conversationId"))
            .or_else(|| val.get("targetConversationId"))
            .or_else(|| val.get("toConvId"))
            .or_else(|| val.get("conv_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                row.get("key")
                    .and_then(Value::as_str)
                    .and_then(|k| k.strip_prefix(&owner_prefix))
                    .and_then(|rest| rest.split(':').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        if let Some(cid) = conv_id {
            *counts.entry(cid).or_insert(0) += 1;
        }
    }
    counts
}

fn compute_queue_breakdown(rows: &[Value]) -> (usize, usize, usize, Vec<Value>) {
    let mut total = 0usize;
    let mut pending = 0usize;
    let mut nonhuman = 0usize;
    let mut by_kind: BTreeMap<&'static str, usize> = BTreeMap::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if obj.get("kind").and_then(Value::as_str) == Some("autopilot") {
            continue;
        }
        total += 1;
        let has_attempt = obj
            .get("attemptId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_attempt {
            pending += 1;
        }
        let sk = conversations::classify_queue_source_kind(obj);
        if sk != "human" {
            nonhuman += 1;
        }
        *by_kind.entry(sk).or_insert(0) += 1;
    }
    let mut pairs: Vec<(&'static str, usize)> = by_kind.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let breakdown = pairs
        .into_iter()
        .map(|(k, c)| json!({ "kind": k, "count": c }))
        .collect();
    (total, pending, nonhuman, breakdown)
}

fn compute_queue_head_status(
    conv_id: &str,
    rows: &[Value],
    active_conv_ids: &BTreeSet<String>,
    blocking_gate_convs: &HashSet<String>,
    now_ms: i64,
) -> &'static str {
    if blocking_gate_convs.contains(conv_id) {
        return "blocked_gate";
    }
    if active_conv_ids.contains(conv_id) {
        return "running";
    }
    if let Some(head) = rows
        .iter()
        .filter_map(Value::as_object)
        .find(|obj| obj.get("kind").and_then(Value::as_str) != Some("autopilot"))
    {
        if head
            .get("attemptId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return "running";
        }
        if head
            .get("leaseTaskId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || head
                .get("leasedUntilMs")
                .and_then(is_strict_int)
                .is_some_and(|until| until > now_ms)
        {
            return "leased";
        }
    }
    "idle"
}

fn inspect_git_integration_status_sync(project_path: &str) -> (usize, bool) {
    let root = Path::new(project_path);
    if !root.is_dir() || !root.join(".git").exists() {
        return (0, false);
    }
    let ahead_refs =
        tofu_project::git_landing_engine::list_ahead_integration_refs(root).unwrap_or_default();
    let ahead: usize = ahead_refs
        .iter()
        .filter_map(|row| row.get("aheadCount").and_then(Value::as_u64))
        .map(|n| n as usize)
        .sum();
    let dirty = ahead_refs.iter().any(|row| {
        row.get("canonicalOverlapPaths")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
    }) || match Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .output()
    {
        Ok(out) if out.status.success() => !String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        _ => false,
    };
    (ahead, dirty)
}

fn parse_queued_conv_ids_for_owner(raw: &Value, owner: i64) -> BTreeSet<String> {
    let rows = match raw {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("conversations"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };
    let mut out = BTreeSet::new();
    for row in rows {
        if let Some(uid) = row
            .get("userId")
            .or_else(|| row.get("user_id"))
            .and_then(is_strict_int)
        {
            if uid != owner {
                continue;
            }
        }
        if let Some(cid) = row
            .get("conversationId")
            .or_else(|| row.get("convId"))
            .or_else(|| row.get("conv_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(cid.to_owned());
        } else if let Some(cid) = row.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            out.insert(cid.to_owned());
        }
    }
    out
}

struct OpenWatchdogFaults {
    stalled_convs: HashSet<String>,
    stalled_projects: HashSet<String>,
    goal_gap_convs: HashSet<String>,
    goal_gap_projects: HashSet<String>,
}

fn collect_open_watchdog_faults(
    live_rows: &[Value],
    open_rows: &[Value],
    owner: i64,
) -> OpenWatchdogFaults {
    let mut out = OpenWatchdogFaults {
        stalled_convs: HashSet::new(),
        stalled_projects: HashSet::new(),
        goal_gap_convs: HashSet::new(),
        goal_gap_projects: HashSet::new(),
    };
    let mut ingest = |val: &Map<String, Value>, require_open_status: bool| {
        if val
            .get("owner")
            .and_then(is_strict_int)
            .is_some_and(|u| u != owner)
        {
            return;
        }
        if require_open_status {
            if val.get("status").and_then(Value::as_str) != Some("open") {
                return;
            }
        } else if router::json_truthy(val.get("resolvedAt"))
            || matches!(
                val.get("status").and_then(Value::as_str),
                Some("resolved" | "closed")
            )
        {
            return;
        }
        let cid = val
            .get("conversationId")
            .or_else(|| val.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if router::is_ephemeral_probe_conv_id(cid) {
            return;
        }
        let project = val
            .get("projectPath")
            .or_else(|| val.get("project_path"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        let kind = val
            .get("kind")
            .or_else(|| val.get("signalKind"))
            .or_else(|| val.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_goal_gap = kind.contains("goal_gap");
        if is_goal_gap {
            if !cid.is_empty() {
                out.goal_gap_convs.insert(cid.to_owned());
            }
            if !project.is_empty() {
                out.goal_gap_projects.insert(project);
            }
        } else {
            if !cid.is_empty() {
                out.stalled_convs.insert(cid.to_owned());
            }
            if !project.is_empty() {
                out.stalled_projects.insert(project);
            }
        }
    };
    for row in live_rows {
        if let Some(val) = row.get("value").and_then(Value::as_object) {
            ingest(val, true);
        }
    }
    for row in open_rows {
        if let Some(val) = row.get("value").and_then(Value::as_object) {
            ingest(val, false);
        }
    }
    out
}

fn scope_label_for_binding(
    kind: &str,
    project_path: &str,
    coordinator_title: Option<&str>,
) -> String {
    if kind == "router" {
        return coordinator_title
            .filter(|s| !s.is_empty())
            .unwrap_or("Global Router")
            .to_owned();
    }
    if kind == "watchdog" {
        return coordinator_title
            .filter(|s| !s.is_empty())
            .unwrap_or("Watchdog")
            .to_owned();
    }
    let name = path_basename(project_path);
    match coordinator_title.filter(|s| !s.is_empty()) {
        Some(title) if !name.is_empty() && !title.eq_ignore_ascii_case(&name) => {
            format!("{name} · {title}")
        }
        Some(title) => title.to_owned(),
        None if !name.is_empty() => name,
        None => "Project Coordinator".to_owned(),
    }
}

async fn handle_attention_read(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_conversations_owner(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let is_admin = principal.is_some_and(|ctx| ctx.has_scope("admin"));
    let now_ms = now_millis();

    let home = router::router_home_location(routes, owner);
    let watchdog = router::watchdog_location(routes, owner);
    let q_prefix = format!("{owner}:");
    let outbox_prefix = format!("u{owner}/outbox/");
    let owner_attn_prefix = format!("{owner}:");
    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );

    let bindings_fut = async {
        let mut all_rows: Vec<Value> = Vec::new();
        let mut after_key = String::new();
        loop {
            let rows = router::coordination_binding_page_with_limit(
                routes,
                owner,
                &after_key,
                router::RECORD_LIST_PROTOCOL_MAX_PAGE,
            )
            .await?;
            let count = rows.len();
            let last_key = rows
                .last()
                .and_then(|row| row.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            all_rows.extend(rows);
            if count < router::RECORD_LIST_PROTOCOL_MAX_PAGE
                || last_key.is_empty()
                || last_key == after_key
            {
                break;
            }
            after_key = last_key;
        }
        let mut row_items: Vec<(String, &Value)> = Vec::with_capacity(all_rows.len());
        for row in &all_rows {
            if let Some(raw_proj) = row
                .get("value")
                .and_then(|v| v.get("projectPath"))
                .and_then(Value::as_str)
            {
                let norm = normalize_project_path(raw_proj);
                if !norm.is_empty() {
                    row_items.push((norm, row));
                }
            }
        }
        let resolved =
            router::resolve_coordination_binding_rows_batch(routes, owner, row_items).await;
        let available: Vec<router::CoordinationBinding> = resolved
            .into_iter()
            .filter_map(Result::ok)
            .filter(|b| b.availability == "available" && !b.conversation_id.is_empty())
            .collect();
        let project_paths: Vec<String> = available
            .iter()
            .filter(|b| b.project_path != home && b.project_path != watchdog)
            .map(|b| b.project_path.clone())
            .collect();
        let (heads, reports, redline_snapshots) = tokio::join!(
            projects::read_progress_heads_batch(routes, owner, &available),
            projects::coordinator_report_metadata_batch(routes, owner, &available),
            join_all(project_paths.iter().map(|pp| async move {
                let snap = project_dispatch_service::load_snapshot(routes, owner, pp).await;
                (pp.clone(), snap)
            })),
        );
        Ok::<_, RouteStorageError>((available, heads, reports, redline_snapshots))
    };

    let lifecycle_fut = async {
        if !is_admin {
            return Vec::new();
        }
        let data_dir = routes.data_dir();
        let now_sec = now_seconds();
        crate::spawn_blocking(move || {
            config_surface::list_pending_lifecycle_approvals(&data_dir, now_sec)
        })
        .await
        .unwrap_or_default()
    };

    let inbox_prefix = format!("{owner}:");
    let watchdog_open_prefix = format!("{owner}:");
    let mut queued_convs_q = Map::new();
    queued_convs_q.insert("user_id".to_owned(), Value::from(owner));
    queued_convs_q.insert(
        "reap_probe_contract".to_owned(),
        Value::String("tofu.queue.reap-probe/v1".to_owned()),
    );
    queued_convs_q.insert("now_ms".to_owned(), Value::from(now_ms));

    let (
        bindings_res,
        busy_jobs_res,
        questions_res,
        outbox_res,
        owner_attn_res,
        lifecycle_records,
        worker_assignments_res,
        lead_inbox_res,
        watchdog_live_sigs_res,
        watchdog_open_sigs_res,
        queued_convs_all_res,
    ) = tokio::join!(
        bindings_fut,
        routes.query("worker_job.active.list", busy_q),
        router::list_namespace_records(routes, owner, router::QUESTIONS_NAMESPACE, &q_prefix),
        router::list_namespace_records(routes, owner, CHANNELS_NAMESPACE, &outbox_prefix),
        router::list_namespace_records(
            routes,
            owner,
            OWNER_ATTENTION_NAMESPACE,
            &owner_attn_prefix
        ),
        lifecycle_fut,
        router::list_namespace_records(routes, owner, router::WORKER_ASSIGNMENT_NAMESPACE, ""),
        router::list_namespace_records(routes, owner, LEAD_INBOX_NAMESPACE, &inbox_prefix),
        router::list_namespace_records(routes, owner, WATCHDOG_SIGNALS_NAMESPACE, "sig:"),
        router::list_namespace_records(
            routes,
            owner,
            WATCHDOG_OPEN_SIGNALS_NAMESPACE,
            &watchdog_open_prefix,
        ),
        routes.query("queue.conversations.list_all", queued_convs_q),
    );

    let (available_bindings, progress_heads, report_views, redline_snapshots) = match bindings_res {
        Ok(tuple) => tuple,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    // Scan live running/queued conversations for active ask_human / write_approval / stdin gates.
    let mut active_conv_ids: BTreeSet<String> = BTreeSet::new();
    let mut live_assignment_ids: HashSet<String> = HashSet::new();
    let busy_jobs_available = busy_jobs_res.is_ok();
    if let Ok(Value::Array(jobs)) = busy_jobs_res {
        for job in &jobs {
            if let Some(cid) = is_active_job_for_owner(job, owner) {
                active_conv_ids.insert(cid);
            }
            if let Some(aid) = job
                .get("assignmentId")
                .or_else(|| job.get("assignment_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_assignment_ids.insert(aid.to_owned());
            }
        }
    }

    let inbox_unread_by_conv = count_lead_inbox_unread(&lead_inbox_res.unwrap_or_default(), owner);
    let watchdog_faults = collect_open_watchdog_faults(
        &watchdog_live_sigs_res.unwrap_or_default(),
        &watchdog_open_sigs_res.unwrap_or_default(),
        owner,
    );

    // Collect every conversation whose queue we want to inspect (all bound leads + any
    // owner conversation reported by `queue.conversations.list_all` + any with unread inbox).
    let mut queue_inspect_convs: BTreeSet<String> = BTreeSet::new();
    for binding in &available_bindings {
        queue_inspect_convs.insert(binding.conversation_id.clone());
    }
    if let Ok(ref raw_queued) = queued_convs_all_res {
        for cid in parse_queued_conv_ids_for_owner(raw_queued, owner) {
            queue_inspect_convs.insert(cid);
        }
    }
    for cid in inbox_unread_by_conv.keys() {
        queue_inspect_convs.insert(cid.clone());
    }

    let snap_ids: Vec<String> = active_conv_ids.iter().cloned().collect();
    let snap_payloads: Vec<Map<String, Value>> = snap_ids
        .iter()
        .map(|cid| {
            Map::from_iter([
                ("conversation_id".to_owned(), Value::String(cid.clone())),
                ("user_id".to_owned(), Value::from(owner)),
                ("window_limit".to_owned(), Value::from(2i64)),
            ])
        })
        .collect();
    let queue_ids: Vec<String> = queue_inspect_convs.iter().cloned().collect();
    let queue_payloads: Vec<Map<String, Value>> = queue_ids
        .iter()
        .map(|cid| {
            Map::from_iter([
                ("conv_id".to_owned(), Value::String(cid.clone())),
                ("user_id".to_owned(), Value::from(owner)),
                ("mode".to_owned(), Value::String("preview".to_owned())),
            ])
        })
        .collect();
    let git_project_paths: Vec<String> = available_bindings
        .iter()
        .filter(|b| b.project_path != home && b.project_path != watchdog)
        .map(|b| b.project_path.clone())
        .collect();

    let (snapshots_res, queues_res, git_statuses) = tokio::join!(
        async {
            if snap_payloads.is_empty() {
                Ok(Vec::new())
            } else {
                routes.query_many("turn.sync.snapshot", snap_payloads).await
            }
        },
        async {
            if queue_payloads.is_empty() {
                Ok(Vec::new())
            } else {
                routes.query_many("queue.list", queue_payloads).await
            }
        },
        join_all(git_project_paths.iter().map(|pp| {
            let pp_owned = pp.clone();
            async move {
                let pp_check = pp_owned.clone();
                let res =
                    crate::spawn_blocking(move || inspect_git_integration_status_sync(&pp_check))
                        .await
                        .unwrap_or((0, false));
                (pp_owned, res)
            }
        })),
    );

    let mut live_gates = LiveTurnGates {
        questions: Vec::new(),
        write_approvals: Vec::new(),
        stdin_requests: Vec::new(),
    };
    if let Ok(snapshots) = snapshots_res {
        for (cid, snap) in snap_ids.iter().zip(snapshots.iter()) {
            extract_live_gates_from_snapshot(cid, snap, &mut live_gates);
        }
    }

    let mut queues_by_conv: HashMap<String, Vec<Value>> = HashMap::new();
    if let Ok(queue_lists) = queues_res {
        for (cid, raw_list) in queue_ids.into_iter().zip(queue_lists) {
            if let Value::Array(rows) = raw_list {
                queues_by_conv.insert(cid, rows);
            }
        }
    }
    let git_status_by_project: HashMap<String, (usize, bool)> = git_statuses.into_iter().collect();

    // Collect every conversation ID whose title we want for clean display labels.
    let mut binding_by_conv: HashMap<String, (&'static str, String, i64)> = HashMap::new();
    let mut conv_by_project: HashMap<String, String> = HashMap::new();
    let mut title_conv_ids: BTreeSet<String> = BTreeSet::new();
    for binding in &available_bindings {
        let kind = if binding.project_path == home {
            "router"
        } else if binding.project_path == watchdog {
            "watchdog"
        } else {
            "project"
        };
        binding_by_conv.insert(
            binding.conversation_id.clone(),
            (kind, binding.project_path.clone(), binding.revision),
        );
        conv_by_project.insert(
            binding.project_path.clone(),
            binding.conversation_id.clone(),
        );
        title_conv_ids.insert(binding.conversation_id.clone());
    }
    for (cid, _, _, _) in &live_gates.questions {
        title_conv_ids.insert(cid.clone());
    }
    for row in &live_gates.write_approvals {
        if let Some(cid) = row.get("conversationId").and_then(Value::as_str) {
            title_conv_ids.insert(cid.to_owned());
        }
    }
    for row in &live_gates.stdin_requests {
        if let Some(cid) = row.get("conversationId").and_then(Value::as_str) {
            title_conv_ids.insert(cid.to_owned());
        }
    }
    let parsed_questions: Vec<(String, String, Value)> = questions_res
        .unwrap_or_default()
        .iter()
        .filter_map(|row| projects::parse_open_question_record(owner, row))
        .collect();
    for (cid, _, _) in &parsed_questions {
        title_conv_ids.insert(cid.clone());
    }
    let owner_attn_rows = owner_attn_res.unwrap_or_default();
    for row in &owner_attn_rows {
        if let Some(cid) = row
            .pointer("/value/coordinatorId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            title_conv_ids.insert(cid.to_owned());
        }
    }

    for cid in queues_by_conv.keys() {
        title_conv_ids.insert(cid.clone());
    }
    for cid in inbox_unread_by_conv.keys() {
        title_conv_ids.insert(cid.clone());
    }

    let mut conv_titles: HashMap<String, String> = HashMap::new();
    if !title_conv_ids.is_empty() {
        let ids: Vec<String> = title_conv_ids.into_iter().collect();
        let payloads: Vec<Map<String, Value>> = ids
            .iter()
            .map(|cid| {
                Map::from_iter([
                    ("conv_id".to_owned(), Value::String(cid.clone())),
                    ("user_id".to_owned(), Value::from(owner)),
                    ("derive_messages".to_owned(), Value::Bool(false)),
                ])
            })
            .collect();
        if let Ok(docs) = routes.query_many("conversation.get", payloads).await {
            for (cid, doc) in ids.into_iter().zip(docs) {
                if let Some(title) = conversation_title_from_doc(&doc) {
                    conv_titles.insert(cid, title);
                }
            }
        }
    }

    let resolve_scope = |conv_id: &str, project_path_override: Option<&str>| -> Value {
        if let Some((bkind, bpath, _)) = binding_by_conv.get(conv_id) {
            let scope = match *bkind {
                "router" => "global_router",
                "watchdog" => "watchdog",
                _ => "project",
            };
            let label =
                scope_label_for_binding(bkind, bpath, conv_titles.get(conv_id).map(String::as_str));
            json!({
                "scope": scope,
                "scopeLabel": label,
                "conversationId": conv_id,
                "projectPath": bpath,
            })
        } else {
            let label = conv_titles
                .get(conv_id)
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| conv_id.to_owned());
            let mut src = Map::new();
            src.insert("scope".to_owned(), Value::String("conversation".to_owned()));
            src.insert("scopeLabel".to_owned(), Value::String(label));
            src.insert(
                "conversationId".to_owned(),
                Value::String(conv_id.to_owned()),
            );
            if let Some(pp) = project_path_override.filter(|s| !s.is_empty()) {
                src.insert("projectPath".to_owned(), Value::String(pp.to_owned()));
            }
            Value::Object(src)
        }
    };

    let mut items: Vec<Value> = Vec::new();
    let mut question_item_idx: HashMap<(String, String), usize> = HashMap::new();
    let mut open_question_ids_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    let mut open_question_turns_by_conv: HashMap<String, HashSet<String>> = HashMap::new();
    let mut blocking_gate_convs: HashSet<String> = HashSet::new();
    let mut board_metrics_by_conv: HashMap<String, LeadBoardMetrics> = HashMap::new();

    // 1. Live `ask_human` / `request_approval` gates from running Turns across ALL conversations.
    for (cid, turn_id, ordinal, pq) in live_gates.questions {
        let gid = pq.guidance_id.trim().to_owned();
        if gid.is_empty() {
            continue;
        }
        let key = (cid.clone(), gid.clone());
        if question_item_idx.contains_key(&key) {
            continue;
        }
        open_question_ids_by_conv
            .entry(cid.clone())
            .or_default()
            .insert(gid.clone());
        if !turn_id.is_empty() {
            open_question_turns_by_conv
                .entry(cid.clone())
                .or_default()
                .insert(turn_id.clone());
        }
        if pq.blocking {
            blocking_gate_convs.insert(cid.clone());
        }
        let tier = if pq.blocking {
            "blocking_gate"
        } else {
            "decision"
        };
        let mut src = resolve_scope(&cid, None);
        if let Some(obj) = src.as_object_mut() {
            obj.insert("turnId".to_owned(), Value::String(turn_id.clone()));
            obj.insert("ordinal".to_owned(), Value::from(ordinal));
            obj.insert("guidanceId".to_owned(), Value::String(gid.clone()));
            obj.insert("hasLiveGate".to_owned(), Value::Bool(true));
        }
        let mut actions = vec![json!("answer")];
        if !pq.blocking {
            actions.push(json!("confirm_default"));
        }
        actions.push(json!("open_conversation"));
        let idx = items.len();
        items.push(json!({
            "id": format!("att:question:{cid}:{gid}"),
            "tier": tier,
            "kind": "ask_human",
            "blocking": pq.blocking,
            "headline": first_non_empty_line(&pq.question),
            "question": pq.question,
            "responseType": pq.response_type,
            "options": pq.options,
            "defaultText": "",
            "recommendation": pq.recommendation.unwrap_or_default(),
            "createdAt": 0,
            "source": src,
            "actions": actions,
        }));
        question_item_idx.insert(key, idx);
    }

    // 2. Live `write_approval` gates from running Turns.
    for row in live_gates.write_approvals {
        let cid = row["conversationId"].as_str().unwrap_or("");
        let approval_id = row["approvalId"].as_str().unwrap_or("");
        if cid.is_empty() || approval_id.is_empty() {
            continue;
        }
        blocking_gate_convs.insert(cid.to_owned());
        let mut src = resolve_scope(cid, None);
        if let Some(obj) = src.as_object_mut() {
            obj.insert("turnId".to_owned(), row["turnId"].clone());
            obj.insert("ordinal".to_owned(), row["ordinal"].clone());
            obj.insert("approvalId".to_owned(), json!(approval_id));
            if let Some(tn) = row
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("toolName".to_owned(), json!(tn));
            }
        }
        let detail = row["detail"].as_str().unwrap_or("");
        items.push(json!({
            "id": format!("att:write_approval:{approval_id}"),
            "tier": "blocking_gate",
            "kind": "write_approval",
            "blocking": true,
            "headline": first_non_empty_line(detail),
            "context": detail,
            "createdAt": row["createdAt"].clone(),
            "source": src,
            "actions": ["approve", "deny", "open_conversation"],
        }));
    }

    // 3. Live `stdin_request` gates from running Turns.
    for row in live_gates.stdin_requests {
        let cid = row["conversationId"].as_str().unwrap_or("");
        let stdin_id = row["stdinId"].as_str().unwrap_or("");
        if cid.is_empty() || stdin_id.is_empty() {
            continue;
        }
        blocking_gate_convs.insert(cid.to_owned());
        let mut src = resolve_scope(cid, None);
        if let Some(obj) = src.as_object_mut() {
            obj.insert("turnId".to_owned(), row["turnId"].clone());
            obj.insert("ordinal".to_owned(), row["ordinal"].clone());
            obj.insert("stdinId".to_owned(), json!(stdin_id));
            if let Some(tn) = row
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("toolName".to_owned(), json!(tn));
            }
        }
        let prompt = row["prompt"].as_str().unwrap_or("");
        items.push(json!({
            "id": format!("att:stdin:{stdin_id}"),
            "tier": "blocking_gate",
            "kind": "stdin_request",
            "blocking": true,
            "headline": first_non_empty_line(prompt),
            "context": prompt,
            "createdAt": row["createdAt"].clone(),
            "source": src,
            "actions": ["send_stdin", "send_eof", "open_conversation"],
        }));
    }

    // 4. Persisted open `request_user_decision` records (`router.proactive.questions.v1`).
    for (cid, gid, entry) in parsed_questions {
        open_question_ids_by_conv
            .entry(cid.clone())
            .or_default()
            .insert(gid.clone());
        let turn_id = entry
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !turn_id.is_empty() {
            open_question_turns_by_conv
                .entry(cid.clone())
                .or_default()
                .insert(turn_id.clone());
        }
        let key = (cid.clone(), gid.clone());
        if let Some(&existing_idx) = question_item_idx.get(&key) {
            if let Some(existing) = items.get_mut(existing_idx).and_then(Value::as_object_mut) {
                if existing
                    .get("createdAt")
                    .and_then(is_strict_int)
                    .unwrap_or(0)
                    == 0
                {
                    existing.insert("createdAt".to_owned(), entry["createdAt"].clone());
                }
                if existing
                    .get("recommendation")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                {
                    if let Some(rec) = entry.get("recommendation").cloned() {
                        existing.insert("recommendation".to_owned(), rec);
                    }
                }
                if existing
                    .get("defaultText")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                {
                    if let Some(def) = entry.get("defaultText").cloned() {
                        existing.insert("defaultText".to_owned(), def);
                    }
                }
            }
            continue;
        }
        let blocking = entry
            .get("blocking")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let question = entry
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let default_text = entry
            .get("defaultText")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let recommendation = entry
            .get("recommendation")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let options: Vec<Value> = entry
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        let label = v
                            .as_str()
                            .or_else(|| v.get("label").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let id = v
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| (i + 1).to_string());
                        Some(json!({ "id": id, "label": label }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let response_type = if options.is_empty() {
            "free_text"
        } else {
            "choice"
        };
        let mut src = resolve_scope(&cid, None);
        if let Some(obj) = src.as_object_mut() {
            if !turn_id.is_empty() {
                obj.insert("turnId".to_owned(), Value::String(turn_id));
            }
            obj.insert("ordinal".to_owned(), entry["ordinal"].clone());
            obj.insert("guidanceId".to_owned(), Value::String(gid.clone()));
            obj.insert("hasLiveGate".to_owned(), Value::Bool(false));
        }
        let mut actions = vec![json!("answer")];
        if !blocking && (!default_text.is_empty() || !recommendation.is_empty()) {
            actions.push(json!("confirm_default"));
        }
        actions.push(json!("open_conversation"));
        let idx = items.len();
        items.push(json!({
            "id": format!("att:question:{cid}:{gid}"),
            "tier": if blocking { "blocking_gate" } else { "decision" },
            "kind": "request_user_decision",
            "blocking": blocking,
            "headline": first_non_empty_line(&question),
            "question": question,
            "responseType": response_type,
            "options": options,
            "defaultText": default_text,
            "recommendation": recommendation,
            "createdAt": entry["createdAt"].clone(),
            "source": src,
            "actions": actions,
        }));
        question_item_idx.insert(key, idx);
    }

    // 5. Coordinator task boards (`owner_decision` merge, `owner_action`, `dangling_decision`),
    //    overdue commitments, and unread reports (`blocked`, `decision`, `delivery`).
    for ((binding, head_res), report_res) in available_bindings
        .iter()
        .zip(progress_heads)
        .zip(report_views)
    {
        let cid = &binding.conversation_id;
        let project_path = &binding.project_path;
        let active_qids = open_question_ids_by_conv
            .get(cid)
            .cloned()
            .unwrap_or_default();
        let base_src = resolve_scope(cid, Some(project_path));

        if let Ok(Some(head)) = head_res {
            let metrics = board_metrics_by_conv.entry(cid.clone()).or_default();
            let translation = head.get("translation").filter(|v| v.is_object());
            if let Some(board) = head.get("board").filter(|v| v.is_object()) {
                let board_updated_at = board
                    .get("updatedAt")
                    .and_then(is_strict_int)
                    .unwrap_or(0)
                    .max(0);
                let tasks = board
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let task_keys: Vec<String> = match head
                    .get("taskKeys")
                    .and_then(Value::as_array)
                    .filter(|arr| arr.len() == tasks.len())
                {
                    Some(arr) => arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    None => plan_transition_in_memory(&Value::Null, &[], board, &Map::new(), false),
                };
                for (task, tkey) in tasks.iter().zip(task_keys.iter()) {
                    if task.get("status").and_then(Value::as_str) != Some("pending") {
                        continue;
                    }
                    let wk = classify_pending_wait_kind(
                        task,
                        Some(&active_qids),
                        Some(&live_assignment_ids),
                        None,
                        None,
                    );
                    let raw_title = task.get("title").and_then(Value::as_str).unwrap_or("");
                    let title = translated_text(translation, raw_title);
                    let blocker = task.get("blocker").and_then(Value::as_object);

                    match wk {
                        PendingWaitKind::OwnerDecision => {
                            metrics.owner_decision += 1;
                            let qid = blocker
                                .and_then(|b| b.get("questionId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            if let Some(&idx) =
                                question_item_idx.get(&(cid.clone(), qid.to_owned()))
                            {
                                if let Some(src_obj) = items
                                    .get_mut(idx)
                                    .and_then(|it| it.get_mut("source"))
                                    .and_then(Value::as_object_mut)
                                {
                                    src_obj.insert("taskKey".to_owned(), json!(tkey));
                                    src_obj.insert("taskTitle".to_owned(), json!(title));
                                }
                            } else {
                                // Fallback: never drop an owner_decision row silently.
                                let q_text = blocker
                                    .and_then(|b| b.get("question"))
                                    .and_then(Value::as_str)
                                    .map(|s| translated_text(translation, s))
                                    .unwrap_or_default();
                                let mut src = base_src.clone();
                                if let Some(obj) = src.as_object_mut() {
                                    obj.insert("taskKey".to_owned(), json!(tkey));
                                    obj.insert("taskTitle".to_owned(), json!(title));
                                    if !qid.is_empty() {
                                        obj.insert("guidanceId".to_owned(), json!(qid));
                                    }
                                }
                                items.push(json!({
                                    "id": format!("att:board_decision:{cid}:{tkey}"),
                                    "tier": "decision",
                                    "kind": "board_owner_action",
                                    "blocking": false,
                                    "headline": title,
                                    "whatToDo": q_text,
                                    "context": task.get("reason").and_then(Value::as_str).map(|s| translated_text(translation, s)).unwrap_or_default(),
                                    "checkCondition": "",
                                    "createdAt": board_updated_at,
                                    "source": src,
                                    "actions": ["reply", "recheck", "open_conversation"],
                                }));
                            }
                        }
                        PendingWaitKind::OwnerAction => {
                            metrics.owner_action += 1;
                            let resource = blocker
                                .and_then(|b| b.get("resource"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let owner_action = blocker
                                .and_then(|b| b.get("ownerAction"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let lower_blob = format!(
                                "{} {} {}",
                                resource.to_ascii_lowercase(),
                                owner_action.to_ascii_lowercase(),
                                title.to_ascii_lowercase()
                            );
                            if lower_blob.contains("overlap")
                                || lower_blob.contains("dirty")
                                || lower_blob.contains("uncommitted")
                                || lower_blob.contains("landing")
                            {
                                metrics.dirty_checkout_blocker = true;
                            }
                            let check = blocker
                                .and_then(|b| b.get("check"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let reason = task
                                .get("reason")
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let context = if !resource.is_empty() && !reason.is_empty() {
                                format!("{resource} — {reason}")
                            } else if !resource.is_empty() {
                                resource
                            } else {
                                reason
                            };
                            let mut src = base_src.clone();
                            if let Some(obj) = src.as_object_mut() {
                                obj.insert("taskKey".to_owned(), json!(tkey));
                                obj.insert("taskTitle".to_owned(), json!(title));
                            }
                            items.push(json!({
                                "id": format!("att:board_action:{cid}:{tkey}"),
                                "tier": "owner_action",
                                "kind": "board_owner_action",
                                "blocking": false,
                                "headline": title,
                                "whatToDo": owner_action,
                                "context": context,
                                "checkCondition": check,
                                "createdAt": board_updated_at,
                                "source": src,
                                "actions": ["recheck", "reply", "open_conversation"],
                            }));
                        }
                        PendingWaitKind::DanglingDecision => {
                            metrics.dangling_decision += 1;
                            let q_text = blocker
                                .and_then(|b| b.get("question"))
                                .and_then(Value::as_str)
                                .map(|s| translated_text(translation, s))
                                .unwrap_or_default();
                            let qid = blocker
                                .and_then(|b| b.get("questionId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let mut src = base_src.clone();
                            if let Some(obj) = src.as_object_mut() {
                                obj.insert("taskKey".to_owned(), json!(tkey));
                                obj.insert("taskTitle".to_owned(), json!(title));
                                if !qid.is_empty() {
                                    obj.insert("guidanceId".to_owned(), json!(qid));
                                }
                            }
                            items.push(json!({
                                "id": format!("att:dangling:{cid}:{tkey}"),
                                "tier": "exception",
                                "kind": "dangling_decision",
                                "blocking": false,
                                "headline": title,
                                "whatToDo": q_text,
                                "context": format!("questionId={qid}"),
                                "createdAt": board_updated_at,
                                "source": src,
                                "actions": ["recheck", "reply", "open_conversation"],
                            }));
                        }
                        PendingWaitKind::ReadyToDispatch => {
                            metrics.ready_to_dispatch += 1;
                        }
                        PendingWaitKind::OrphanedDispatch => {
                            metrics.orphaned_dispatch += 1;
                        }
                        PendingWaitKind::ExternalResource => {
                            metrics.external_resource += 1;
                        }
                        _ => {}
                    }
                }
            }

            // Overdue commitments on this Coordinator board.
            if let Some(commitments) = head.get("commitments").and_then(Value::as_array) {
                for commitment in commitments {
                    if commitment.get("state").and_then(Value::as_str) != Some("open") {
                        continue;
                    }
                    let due_at = commitment
                        .get("dueAt")
                        .and_then(is_strict_int)
                        .unwrap_or(i64::MAX);
                    if due_at >= now_ms {
                        continue;
                    }
                    let title = commitment
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let slips = commitment.get("slips").and_then(is_strict_int).unwrap_or(0);
                    let mut src = base_src.clone();
                    if let Some(obj) = src.as_object_mut() {
                        obj.insert("dueAt".to_owned(), json!(due_at));
                        obj.insert("slips".to_owned(), json!(slips));
                    }
                    items.push(json!({
                        "id": format!("att:commitment:{cid}:{due_at}:{}", &sha256_hex(title.as_bytes())[..12]),
                        "tier": "exception",
                        "kind": "overdue_commitment",
                        "blocking": false,
                        "headline": title,
                        "context": "",
                        "createdAt": due_at,
                        "source": src,
                        "actions": ["reply", "open_conversation"],
                    }));
                }
            }
        }

        // Unread coordinator reports (`blocked`, `decision`, `delivery`).
        if let Ok(report) = report_res {
            let unread = report
                .get("unread")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if unread {
                if let Some(latest) = report.get("latest").and_then(Value::as_object) {
                    let rkind = latest.get("kind").and_then(Value::as_str).unwrap_or("");
                    let turn_id = latest
                        .get("turnId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let skip_decision_dup = rkind == "decision"
                        && open_question_turns_by_conv
                            .get(cid)
                            .is_some_and(|turns| turns.contains(&turn_id));
                    if !skip_decision_dup && matches!(rkind, "blocked" | "decision" | "delivery") {
                        let (tier, item_kind, actions) = match rkind {
                            "blocked" => (
                                "exception",
                                "blocked_report",
                                json!(["mark_read", "reply", "open_conversation"]),
                            ),
                            "decision" => (
                                "decision",
                                "decision_report",
                                json!(["reply", "mark_read", "open_conversation"]),
                            ),
                            _ => (
                                "deliverable",
                                "delivery_report",
                                json!(["mark_read", "open_conversation"]),
                            ),
                        };
                        let title = latest
                            .get("translatedTitle")
                            .or_else(|| latest.get("title"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let created_at = latest
                            .get("createdAt")
                            .and_then(is_strict_int)
                            .unwrap_or(0)
                            .max(0);
                        let ordinal = latest.get("ordinal").and_then(is_strict_int).unwrap_or(0);
                        let mut src = base_src.clone();
                        if let Some(obj) = src.as_object_mut() {
                            obj.insert("turnId".to_owned(), json!(turn_id));
                            obj.insert("ordinal".to_owned(), json!(ordinal));
                            obj.insert("bindingRevision".to_owned(), json!(binding.revision));
                            obj.insert("reportKind".to_owned(), json!(rkind));
                        }
                        items.push(json!({
                            "id": format!("att:report:{cid}:{turn_id}"),
                            "tier": tier,
                            "kind": item_kind,
                            "blocking": false,
                            "headline": title,
                            "context": "",
                            "createdAt": created_at,
                            "source": src,
                            "actions": actions,
                        }));
                    }
                }
            }
        }
    }

    // 6. Live DAG redline decisions across bound projects.
    for (project_path, snap_res) in redline_snapshots {
        let Ok(snapshot) = snap_res else {
            continue;
        };
        let coord_id = conv_by_project
            .get(&project_path)
            .cloned()
            .unwrap_or_default();
        let base_src = if !coord_id.is_empty() {
            resolve_scope(&coord_id, Some(&project_path))
        } else {
            json!({
                "scope": "project",
                "scopeLabel": path_basename(&project_path),
                "projectPath": project_path,
            })
        };
        for card in live_redline_decisions(&snapshot, now_ms) {
            if !coord_id.is_empty() {
                blocking_gate_convs.insert(coord_id.clone());
            }
            let options: Vec<Value> = card
                .options
                .iter()
                .map(|opt| {
                    json!({
                        "id": opt.option_id,
                        "label": opt.label,
                        "description": opt.impact_summary,
                    })
                })
                .collect();
            let mut src = base_src.clone();
            if let Some(obj) = src.as_object_mut() {
                obj.insert("decisionId".to_owned(), json!(card.decision_id));
                obj.insert("taskNodeId".to_owned(), json!(card.task_node_id));
            }
            items.push(json!({
                "id": format!("att:redline:{}", card.decision_id),
                "tier": "blocking_gate",
                "kind": "dag_redline",
                "blocking": true,
                "headline": first_non_empty_line(&card.question_title),
                "question": card.question_title,
                "context": if card.redline_evidence.is_empty() {
                    format!("{:?}", card.category)
                } else {
                    card.redline_evidence.clone()
                },
                "responseType": "choice",
                "options": options,
                "createdAt": card.created_at_ms,
                "source": src,
                "actions": ["resolve", "open_conversation"],
            }));
        }
    }

    // 7. Pending server lifecycle approvals (admin scope only).
    for rec in lifecycle_records {
        let approval_id = rec
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if approval_id.is_empty() {
            continue;
        }
        let action_name = rec
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("restart");
        let reason = rec.get("reason").and_then(Value::as_str).unwrap_or("");
        let requested_at_ms = rec
            .get("requested_at")
            .and_then(Value::as_f64)
            .map(|sec| (sec * 1000.0) as i64)
            .unwrap_or(0)
            .max(0);
        items.push(json!({
            "id": format!("att:lifecycle:{approval_id}"),
            "tier": "blocking_gate",
            "kind": "lifecycle_approval",
            "blocking": true,
            "headline": if reason.is_empty() { format!("Server {action_name} approval") } else { first_non_empty_line(reason) },
            "context": reason,
            "createdAt": requested_at_ms,
            "source": {
                "scope": "system",
                "scopeLabel": "System Lifecycle",
                "approvalId": approval_id,
                "lifecycleAction": action_name,
            },
            "actions": ["approve", "deny"],
        }));
    }

    // 8. Pending channel outbox drafts (`channels.v1`, `state == "draft"`).
    for row in outbox_res.unwrap_or_default() {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val.get("state").and_then(Value::as_str) != Some("draft") {
            continue;
        }
        let item_id = val
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if item_id.is_empty() {
            continue;
        }
        let thread = val.get("thread").and_then(Value::as_str).unwrap_or("");
        let text = val
            .get("text")
            .or_else(|| val.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let created_at = val
            .get("createdAtMs")
            .or_else(|| val.get("updatedAtMs"))
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let headline = {
            let line = first_non_empty_line(text);
            if line.is_empty() {
                format!("Outbox draft · {thread}")
            } else {
                line
            }
        };
        items.push(json!({
            "id": format!("att:outbox:{item_id}"),
            "tier": "decision",
            "kind": "outbox_draft",
            "blocking": false,
            "headline": headline,
            "context": text,
            "createdAt": created_at,
            "source": {
                "scope": "channel",
                "scopeLabel": thread,
                "itemId": item_id,
                "thread": thread,
            },
            "actions": ["approve", "discard"],
        }));
    }

    // 9. Open durable owner-attention records (`router.owner.attention.v1`).
    for row in owner_attn_rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val.get("status").and_then(Value::as_str) != Some("open") {
            continue;
        }
        let rec_id = val.get("id").and_then(Value::as_str).unwrap_or("");
        if rec_id.is_empty() {
            continue;
        }
        let cid = val
            .get("coordinatorId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let project_path = val.get("projectPath").and_then(Value::as_str).unwrap_or("");
        let kind = val.get("kind").and_then(Value::as_str).unwrap_or("notice");
        let task_count = val
            .get("terminalTaskCount")
            .and_then(is_strict_int)
            .unwrap_or(0);
        let created_at = val
            .get("createdAtMs")
            .and_then(is_strict_int)
            .unwrap_or(0)
            .max(0);
        let mut src = if !cid.is_empty() {
            resolve_scope(cid, Some(project_path))
        } else {
            json!({
                "scope": "project",
                "scopeLabel": path_basename(project_path),
                "projectPath": project_path,
            })
        };
        if let Some(obj) = src.as_object_mut() {
            obj.insert("recordId".to_owned(), json!(rec_id));
            obj.insert("attentionKind".to_owned(), json!(kind));
            obj.insert("terminalTaskCount".to_owned(), json!(task_count));
        }
        let tasks_summary = val
            .get("tasks")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("title").and_then(Value::as_str))
                    .take(4)
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        items.push(json!({
            "id": format!("att:owner_record:{rec_id}"),
            "tier": "deliverable",
            "kind": "owner_attention_record",
            "blocking": false,
            "headline": if tasks_summary.is_empty() {
                format!("{} ({task_count})", path_basename(project_path))
            } else {
                tasks_summary
            },
            "context": kind,
            "createdAt": created_at,
            "source": src,
            "actions": ["acknowledge", "open_conversation"],
        }));
    }

    // Deterministic order: blocking_gate > decision > owner_action > exception > deliverable.
    // Within actionable tiers: oldest first (FIFO so nothing starves); deliverables newest first.
    items.sort_by(|a, b| {
        let ta = a.get("tier").and_then(Value::as_str).unwrap_or("");
        let tb = b.get("tier").and_then(Value::as_str).unwrap_or("");
        let ra = tier_rank(ta);
        let rb = tier_rank(tb);
        if ra != rb {
            return ra.cmp(&rb);
        }
        let ca = a.get("createdAt").and_then(is_strict_int).unwrap_or(0);
        let cb = b.get("createdAt").and_then(is_strict_int).unwrap_or(0);
        let ord = if ta == "deliverable" {
            cb.cmp(&ca)
        } else {
            ca.cmp(&cb)
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        ia.cmp(ib)
    });

    let mut blocking_gate = 0usize;
    let mut decision = 0usize;
    let mut owner_action = 0usize;
    let mut exception = 0usize;
    let mut deliverable = 0usize;
    for item in &items {
        match item.get("tier").and_then(Value::as_str).unwrap_or("") {
            "blocking_gate" => blocking_gate += 1,
            "decision" => decision += 1,
            "owner_action" => owner_action += 1,
            "exception" => exception += 1,
            "deliverable" => deliverable += 1,
            _ => {}
        }
    }
    let action_required = blocking_gate + decision + owner_action;
    let updates = exception + deliverable;
    let total = items.len();

    // Build unified `operations` telemetry (`leads`, `workerFailures`, `queueBacklogs`).
    let mut worker_failures: Vec<Value> = Vec::new();
    let mut active_workers_by_coord: HashMap<String, usize> = HashMap::new();
    let mut failed_workers_by_coord: HashMap<String, usize> = HashMap::new();
    let mut merge_failed_by_coord: HashSet<String> = HashSet::new();
    let mut seen_assignment_ids: HashSet<String> = HashSet::new();

    for row in worker_assignments_res.unwrap_or_default() {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let key_str = row.get("key").and_then(Value::as_str).unwrap_or("");
        let row_owner = val
            .get("owner")
            .or_else(|| val.get("user_id"))
            .or_else(|| val.get("userId"))
            .and_then(is_strict_int);
        let owner_prefix = format!("{owner}:");
        let owned = match row_owner {
            Some(u) => u == owner,
            None => key_str.starts_with(&owner_prefix),
        };
        if !owned {
            continue;
        }
        let aid = val
            .get("assignment_id")
            .or_else(|| val.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        if aid.is_empty() || !seen_assignment_ids.insert(aid.clone()) {
            continue;
        }
        let worker_conv = val
            .get("worker_conversation_id")
            .or_else(|| val.get("workerConversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let proj_path = val
            .get("project_path")
            .or_else(|| val.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        let coord_conv = val
            .get("parent_conversation_id")
            .or_else(|| val.get("parentConversationId"))
            .or_else(|| val.get("coordinatorId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| conv_by_project.get(&proj_path).cloned())
            .unwrap_or_default();
        let status_raw = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_live = (!worker_conv.is_empty() && active_conv_ids.contains(&worker_conv))
            || live_assignment_ids.contains(&aid);
        if is_live || matches!(status_raw.as_str(), "pending" | "queued" | "starting") {
            if !coord_conv.is_empty() {
                *active_workers_by_coord.entry(coord_conv).or_insert(0) += 1;
            }
            continue;
        }
        if worker_assignment_is_archived_or_reviewed(val) {
            continue;
        }
        let failure_status = match status_raw.as_str() {
            "failed" | "error" => Some("failed"),
            "stalled" => Some("stalled"),
            "orphaned" => Some("orphaned"),
            "running" | "in_progress" | "active" | "claimed" if busy_jobs_available => {
                Some("orphaned")
            }
            _ => None,
        };
        let Some(failure_status) = failure_status else {
            continue;
        };
        let error_summary = extract_worker_error_summary(val);
        let error_class = classify_worker_error_class(val, &error_summary);
        if !coord_conv.is_empty() {
            *failed_workers_by_coord
                .entry(coord_conv.clone())
                .or_insert(0) += 1;
            if error_class == "merge_failed" {
                merge_failed_by_coord.insert(coord_conv.clone());
            }
        }
        let title = val
            .get("title")
            .or_else(|| val.get("objective"))
            .or_else(|| val.get("brief"))
            .and_then(Value::as_str)
            .map(first_non_empty_line)
            .unwrap_or_default();
        let updated_at_ms = extract_worker_updated_at_ms(val);
        worker_failures.push(json!({
            "assignmentId": aid,
            "workerConversationId": worker_conv,
            "coordinatorConversationId": coord_conv,
            "projectPath": proj_path,
            "title": title,
            "status": failure_status,
            "errorClass": error_class,
            "errorSummary": error_summary,
            "updatedAtMs": updated_at_ms,
        }));
    }
    worker_failures.sort_by(|a, b| {
        let ua = a.get("updatedAtMs").and_then(is_strict_int).unwrap_or(0);
        let ub = b.get("updatedAtMs").and_then(is_strict_int).unwrap_or(0);
        ub.cmp(&ua).then_with(|| {
            let ia = a.get("assignmentId").and_then(Value::as_str).unwrap_or("");
            let ib = b.get("assignmentId").and_then(Value::as_str).unwrap_or("");
            ia.cmp(ib)
        })
    });

    let mut ops_leads: Vec<Value> = Vec::with_capacity(available_bindings.len());
    for binding in &available_bindings {
        let cid = &binding.conversation_id;
        let project_path = &binding.project_path;
        let (bkind, role) = if *project_path == home {
            ("router", "global_router")
        } else if *project_path == watchdog {
            ("watchdog", "watchdog")
        } else {
            ("project", "project_coordinator")
        };
        let title = conv_titles
            .get(cid)
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| scope_label_for_binding(bkind, project_path, None));
        let queue_rows = queues_by_conv.get(cid).map(Vec::as_slice).unwrap_or(&[]);
        let (queue_depth, pending_queue_count, nonhuman_queue_count, queue_breakdown) =
            compute_queue_breakdown(queue_rows);
        let inbox_unread = inbox_unread_by_conv.get(cid).copied().unwrap_or(0);
        let active_workers = active_workers_by_coord.get(cid).copied().unwrap_or(0);
        let failed_workers = failed_workers_by_coord.get(cid).copied().unwrap_or(0);
        let open_questions = open_question_ids_by_conv
            .get(cid)
            .map(HashSet::len)
            .unwrap_or(0);
        let (integration_ahead, checkout_has_local_edits) = git_status_by_project
            .get(project_path)
            .copied()
            .unwrap_or((0, false));
        let has_merge_failed = merge_failed_by_coord.contains(cid);
        let metrics = board_metrics_by_conv.get(cid);
        let dirty_checkout = checkout_has_local_edits
            || has_merge_failed
            || metrics.is_some_and(|m| m.dirty_checkout_blocker);
        let is_running = active_conv_ids.contains(cid);
        let has_blocking_gate = blocking_gate_convs.contains(cid);
        let has_stalled_fault = watchdog_faults.stalled_convs.contains(cid)
            || watchdog_faults.stalled_projects.contains(project_path);
        let has_goal_gap_signal = watchdog_faults.goal_gap_convs.contains(cid)
            || watchdog_faults.goal_gap_projects.contains(project_path);
        let board_owner_decision = metrics.map_or(0, |m| m.owner_decision);
        let board_owner_action = metrics.map_or(0, |m| m.owner_action);
        let board_external_resource = metrics.map_or(0, |m| m.external_resource);
        let board_ready = metrics.map_or(0, |m| m.ready_to_dispatch);
        let board_orphaned = metrics.map_or(0, |m| m.orphaned_dispatch);
        let board_dangling = metrics.map_or(0, |m| m.dangling_decision);
        let board_dirty_blocker = metrics.is_some_and(|m| m.dirty_checkout_blocker);

        let (phase, phase_reason) = if has_blocking_gate {
            (
                "waiting_human_gate",
                "Waiting for explicit owner approval or blocking human input".to_owned(),
            )
        } else if queue_depth > 0 && (is_running || nonhuman_queue_count > 0) {
            (
                "queue_jammed",
                format!("{queue_depth} queued item(s) stacked behind active or pending work"),
            )
        } else if is_running {
            ("running", "Active lead turn executing".to_owned())
        } else if has_merge_failed
            || (integration_ahead > 0 && checkout_has_local_edits)
            || board_dirty_blocker
        {
            (
                "blocked_dirty_checkout",
                "Integration landing blocked by overlapping local checkout edits".to_owned(),
            )
        } else if open_questions > 0 || board_owner_decision > 0 {
            let count = open_questions.max(board_owner_decision);
            (
                "blocked_owner_decision",
                format!("Waiting on {count} open owner decision(s)"),
            )
        } else if board_owner_action > 0 || board_external_resource > 0 {
            let count = board_owner_action + board_external_resource;
            (
                "blocked_external",
                format!("Blocked on {count} external resource or owner action item(s)"),
            )
        } else if has_stalled_fault {
            (
                "stalled_fault",
                "Open watchdog stall or fault signal requires intervention".to_owned(),
            )
        } else if board_ready > 0 || board_orphaned > 0 || board_dangling > 0 || has_goal_gap_signal
        {
            let count = board_ready + board_orphaned + board_dangling;
            (
                "goal_gap_ready",
                if count > 0 {
                    format!("{count} revivable or ready board task(s) waiting to dispatch")
                } else {
                    "Goal gap ready for coordinator dispatch".to_owned()
                },
            )
        } else {
            ("idle_clean", "No pending blockers or backlog".to_owned())
        };

        let mut available_actions: Vec<&'static str> = Vec::new();
        if pending_queue_count > 0 {
            available_actions.push("clear_pending_queue");
        }
        if matches!(
            phase,
            "goal_gap_ready" | "stalled_fault" | "blocked_external" | "blocked_dirty_checkout"
        ) || (!is_running && (queue_depth > 0 || inbox_unread > 0 || failed_workers > 0))
        {
            available_actions.push("revive_lead");
        }
        if role == "project_coordinator" && integration_ahead > 0 {
            available_actions.push("sync_integration_branch");
        }

        ops_leads.push(json!({
            "conversationId": cid,
            "role": role,
            "title": title,
            "projectPath": project_path,
            "phase": phase,
            "phaseReason": phase_reason,
            "queueDepth": queue_depth,
            "inboxUnreadCount": inbox_unread,
            "queueBreakdown": queue_breakdown,
            "activeWorkers": active_workers,
            "failedWorkers": failed_workers,
            "openQuestions": open_questions,
            "dirtyCheckout": dirty_checkout,
            "integrationAhead": integration_ahead,
            "availableActions": available_actions,
        }));
    }
    ops_leads.sort_by(|a, b| {
        let rank = |v: &Value| match v.get("role").and_then(Value::as_str).unwrap_or("") {
            "global_router" => 0u8,
            "watchdog" => 1,
            _ => 2,
        };
        rank(a).cmp(&rank(b)).then_with(|| {
            let pa = a.get("projectPath").and_then(Value::as_str).unwrap_or("");
            let pb = b.get("projectPath").and_then(Value::as_str).unwrap_or("");
            pa.cmp(pb)
        })
    });

    let mut backlog_conv_ids: BTreeSet<String> = BTreeSet::new();
    for (cid, rows) in &queues_by_conv {
        if rows
            .iter()
            .any(|r| r.get("kind").and_then(Value::as_str) != Some("autopilot"))
        {
            backlog_conv_ids.insert(cid.clone());
        }
    }
    for (cid, &unread) in &inbox_unread_by_conv {
        if unread > 0 {
            backlog_conv_ids.insert(cid.clone());
        }
    }
    let mut queue_backlogs: Vec<Value> = Vec::new();
    for cid in backlog_conv_ids {
        let rows = queues_by_conv.get(&cid).map(Vec::as_slice).unwrap_or(&[]);
        let (queue_depth, _, _, breakdown) = compute_queue_breakdown(rows);
        let inbox_unread = inbox_unread_by_conv.get(&cid).copied().unwrap_or(0);
        if queue_depth == 0 && inbox_unread == 0 {
            continue;
        }
        let role = match binding_by_conv.get(&cid).map(|(k, _, _)| *k) {
            Some("router") => "global_router",
            Some("watchdog") => "watchdog",
            Some(_) => "project_coordinator",
            None => "chat",
        };
        let title = conv_titles
            .get(&cid)
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                binding_by_conv
                    .get(&cid)
                    .map(|(k, p, _)| scope_label_for_binding(k, p, None))
            })
            .unwrap_or_else(|| cid.clone());
        let head_status =
            compute_queue_head_status(&cid, rows, &active_conv_ids, &blocking_gate_convs, now_ms);
        queue_backlogs.push(json!({
            "conversationId": cid,
            "title": title,
            "role": role,
            "queueDepth": queue_depth,
            "inboxUnreadCount": inbox_unread,
            "headStatus": head_status,
            "breakdown": breakdown,
        }));
    }
    queue_backlogs.sort_by(|a, b| {
        let ta = a.get("queueDepth").and_then(is_strict_int).unwrap_or(0)
            + a.get("inboxUnreadCount")
                .and_then(is_strict_int)
                .unwrap_or(0);
        let tb = b.get("queueDepth").and_then(is_strict_int).unwrap_or(0)
            + b.get("inboxUnreadCount")
                .and_then(is_strict_int)
                .unwrap_or(0);
        tb.cmp(&ta).then_with(|| {
            let ca = a
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cb = b
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            ca.cmp(cb)
        })
    });

    let payload = json!({
        "generatedAt": now_ms,
        "items": items,
        "counts": {
            "blockingGate": blocking_gate,
            "decision": decision,
            "ownerAction": owner_action,
            "exception": exception,
            "deliverable": deliverable,
            "actionRequired": action_required,
            "updates": updates,
            "total": total,
        },
        "operations": {
            "leads": ops_leads,
            "workerFailures": worker_failures,
            "queueBacklogs": queue_backlogs,
        },
    });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

fn headers_with_idempotency(headers: &HeaderMap, fallback_key: &str) -> HeaderMap {
    let mut out = headers.clone();
    if !out.contains_key("idempotency-key") {
        if let Ok(val) = HeaderValue::from_str(fallback_key) {
            out.insert(HeaderName::from_static("idempotency-key"), val);
        }
    }
    if !out.contains_key("content-type") {
        out.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
    }
    out
}

fn require_non_empty<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

async fn acknowledge_owner_attention_record(
    routes: &NativeRoutes,
    owner: i64,
    record_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let key = format!("{owner}:{record_id}");
    for _ in 0..8 {
        let mut get_p = Map::new();
        get_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_ATTENTION_NAMESPACE.to_owned()),
        );
        get_p.insert("key".to_owned(), Value::String(key.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        let current = match routes.query("record.get", get_p).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let Some(row_obj) = current.as_object() else {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        };
        let (Some(mut val), Some(ver)) = (
            row_obj.get("value").and_then(Value::as_object).cloned(),
            row_obj.get("version").and_then(is_strict_int),
        ) else {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        };
        if val.get("owner").and_then(is_strict_int) != Some(owner) {
            return v4_not_found(method, "Owner attention record not found", path, request_id);
        }
        if val.get("status").and_then(Value::as_str) == Some("resolved") {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "recordId": record_id, "status": "resolved", "alreadyResolved": true }),
                request_id,
            );
        }
        let now_ms = now_millis();
        val.insert("status".to_owned(), Value::String("resolved".to_owned()));
        val.insert("resolvedAtMs".to_owned(), Value::from(now_ms));
        val.insert("resolvedBy".to_owned(), Value::from(owner));
        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_ATTENTION_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key.clone()));
        put_p.insert("user_id".to_owned(), Value::from(owner));
        put_p.insert("value".to_owned(), Value::Object(val));
        put_p.insert("expected_version".to_owned(), Value::from(ver));
        let cmd_id = format!(
            "owner-attn-ack:{owner}:{}:{ver}",
            &sha256_hex(record_id.as_bytes())[..16]
        );
        match routes.command("record.put", put_p, Some(cmd_id)).await {
            Ok(_) => {
                routes.notify_attention_changed(owner, "owner_attention_record");
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "recordId": record_id, "status": "resolved", "resolvedAtMs": now_ms }),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    v4_conflict(
        method,
        "Concurrent update while acknowledging owner attention record",
        path,
        request_id,
    )
}

fn optional_string_list(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = obj.get(key) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(arr) = raw.as_array() else {
        return Err(format!("{key} must be an array of strings"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("{key} entries must be non-empty strings"));
        };
        out.push(s.to_owned());
    }
    Ok(Some(out))
}

async fn find_owned_worker_assignment(
    routes: &NativeRoutes,
    owner: i64,
    assignment_id: &str,
) -> Result<Option<(String, Map<String, Value>, i64)>, RouteStorageError> {
    for key in [format!("{owner}:{assignment_id}"), assignment_id.to_owned()] {
        let mut get_p = Map::new();
        get_p.insert(
            "namespace".to_owned(),
            Value::String(router::WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
        );
        get_p.insert("key".to_owned(), Value::String(key.clone()));
        get_p.insert("user_id".to_owned(), Value::from(owner));
        if let Value::Object(row) = routes.query("record.get", get_p).await? {
            if let (Some(val), Some(ver)) = (
                row.get("value").and_then(Value::as_object).cloned(),
                row.get("version").and_then(is_strict_int),
            ) {
                let row_owner = val
                    .get("owner")
                    .or_else(|| val.get("user_id"))
                    .or_else(|| val.get("userId"))
                    .and_then(is_strict_int);
                let owner_ok = match row_owner {
                    Some(u) => u == owner,
                    None => key.starts_with(&format!("{owner}:")),
                };
                if owner_ok {
                    return Ok(Some((key, val, ver)));
                }
            }
        }
    }
    Ok(None)
}

async fn handle_archive_failed_worker(
    routes: &NativeRoutes,
    owner: i64,
    assignment_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    for _ in 0..8 {
        let found = match find_owned_worker_assignment(routes, owner, assignment_id).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let Some((key, mut val, ver)) = found else {
            return v4_not_found(method, "Worker assignment not found", path, request_id);
        };
        let now_ms = now_millis();
        if worker_assignment_is_archived_or_reviewed(&val) {
            return v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "assignmentId": assignment_id,
                    "reviewStatus": val.get("review_status").cloned().unwrap_or_else(|| json!("dismissed")),
                    "archivedByOwnerAt": val.get("archivedByOwnerAt").cloned().unwrap_or_else(|| json!(now_ms)),
                    "alreadyArchived": true,
                }),
                request_id,
            );
        }
        val.insert(
            "review_status".to_owned(),
            Value::String("dismissed".to_owned()),
        );
        val.insert("archivedByOwnerAt".to_owned(), Value::from(now_ms));
        val.insert("archivedByOwner".to_owned(), Value::from(owner));
        val.insert("updated_at_ms".to_owned(), Value::from(now_ms));

        let mut put_p = Map::new();
        put_p.insert(
            "namespace".to_owned(),
            Value::String(router::WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
        );
        put_p.insert("key".to_owned(), Value::String(key.clone()));
        put_p.insert("user_id".to_owned(), Value::from(owner));
        put_p.insert("value".to_owned(), Value::Object(val));
        put_p.insert("expected_version".to_owned(), Value::from(ver));
        let ver_str = ver.to_string();
        let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
            "worker-archive",
            owner,
            format!("worker-archive:{assignment_id}:{ver}"),
            &[assignment_id, ver_str.as_str()],
        );
        match routes.command("record.put", put_p, Some(cmd_id)).await {
            Ok(_) => {
                routes.office_reports.invalidate(Some(owner));
                routes.notify_attention_changed(owner, "archive_failed_worker");
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "assignmentId": assignment_id,
                        "reviewStatus": "dismissed",
                        "archivedByOwnerAt": now_ms,
                    }),
                    request_id,
                );
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    }
    v4_conflict(
        method,
        "Concurrent update while archiving failed worker assignment",
        path,
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_bulk_archive_failed_workers(
    routes: &NativeRoutes,
    owner: i64,
    project_path_opt: Option<&str>,
    assignment_ids_opt: Option<&[String]>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = project_path_opt
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let id_filter: Option<HashSet<String>> = assignment_ids_opt
        .filter(|list| !list.is_empty())
        .map(|list| list.iter().cloned().collect());
    if norm_project.is_none() && id_filter.is_none() {
        return v4_bad_request(
            method,
            "projectPath or non-empty assignmentIds is required",
            path,
            request_id,
        );
    }

    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );

    let (rows_res, busy_jobs_res) = tokio::join!(
        router::list_namespace_records(routes, owner, router::WORKER_ASSIGNMENT_NAMESPACE, ""),
        routes.query("worker_job.active.list", busy_q),
    );
    let rows = match rows_res {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let mut active_conv_ids: HashSet<String> = HashSet::new();
    let mut live_assignment_ids: HashSet<String> = HashSet::new();
    let busy_jobs_available = busy_jobs_res.is_ok();
    if let Ok(Value::Array(jobs)) = busy_jobs_res {
        for job in &jobs {
            if let Some(cid) = is_active_job_for_owner(job, owner) {
                active_conv_ids.insert(cid);
            }
            if let Some(aid) = job
                .get("assignmentId")
                .or_else(|| job.get("assignment_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                live_assignment_ids.insert(aid.to_owned());
            }
        }
    }

    let owner_prefix = format!("{owner}:");
    let mut archived_ids: Vec<String> = Vec::new();
    let mut already_archived_count: usize = 0;
    let mut skipped_live_count: usize = 0;
    let mut seen_aids: HashSet<String> = HashSet::new();

    for row in rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let key_str = row.get("key").and_then(Value::as_str).unwrap_or("");
        let row_owner = val
            .get("owner")
            .or_else(|| val.get("user_id"))
            .or_else(|| val.get("userId"))
            .and_then(is_strict_int);
        let owned = match row_owner {
            Some(u) => u == owner,
            None => key_str.starts_with(&owner_prefix),
        };
        if !owned {
            continue;
        }
        let aid = val
            .get("assignment_id")
            .or_else(|| val.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_owned();
        if aid.is_empty() || !seen_aids.insert(aid.clone()) {
            continue;
        }
        if let Some(ref wanted_ids) = id_filter {
            if !wanted_ids.contains(&aid) {
                continue;
            }
        }
        if let Some(ref wanted_proj) = norm_project {
            let proj_path = val
                .get("project_path")
                .or_else(|| val.get("projectPath"))
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .unwrap_or_default();
            if proj_path != *wanted_proj {
                continue;
            }
        }
        let worker_conv = val
            .get("worker_conversation_id")
            .or_else(|| val.get("workerConversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let is_live = (!worker_conv.is_empty() && active_conv_ids.contains(worker_conv))
            || live_assignment_ids.contains(&aid);
        if is_live {
            skipped_live_count += 1;
            continue;
        }
        let status_raw = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_failure = matches!(
            status_raw.as_str(),
            "failed" | "error" | "stalled" | "orphaned"
        ) || (busy_jobs_available
            && matches!(
                status_raw.as_str(),
                "running" | "in_progress" | "active" | "claimed"
            ));
        if !is_failure {
            continue;
        }
        if worker_assignment_is_archived_or_reviewed(val) {
            already_archived_count += 1;
            continue;
        }

        // Apply CAS dismissal using the current record version (re-reading on conflict).
        let mut cur_key = key_str.to_owned();
        let mut cur_val = val.clone();
        let mut cur_ver = row.get("version").and_then(is_strict_int).unwrap_or(0);
        for attempt in 0..8 {
            if attempt > 0 || cur_ver <= 0 || cur_key.is_empty() {
                match find_owned_worker_assignment(routes, owner, &aid).await {
                    Ok(Some((k, v, ver))) => {
                        cur_key = k;
                        cur_val = v;
                        cur_ver = ver;
                    }
                    Ok(None) => break,
                    Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
                }
            }
            if worker_assignment_is_archived_or_reviewed(&cur_val) {
                already_archived_count += 1;
                break;
            }
            let now_ms = now_millis();
            cur_val.insert(
                "review_status".to_owned(),
                Value::String("dismissed".to_owned()),
            );
            cur_val.insert("archivedByOwnerAt".to_owned(), Value::from(now_ms));
            cur_val.insert("archivedByOwner".to_owned(), Value::from(owner));
            cur_val.insert("updated_at_ms".to_owned(), Value::from(now_ms));

            let mut put_p = Map::new();
            put_p.insert(
                "namespace".to_owned(),
                Value::String(router::WORKER_ASSIGNMENT_NAMESPACE.to_owned()),
            );
            put_p.insert("key".to_owned(), Value::String(cur_key.clone()));
            put_p.insert("user_id".to_owned(), Value::from(owner));
            put_p.insert("value".to_owned(), Value::Object(cur_val.clone()));
            put_p.insert("expected_version".to_owned(), Value::from(cur_ver));
            let ver_str = cur_ver.to_string();
            let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
                "worker-bulk-archive",
                owner,
                format!("worker-bulk-archive:{aid}:{cur_ver}"),
                &[aid.as_str(), ver_str.as_str()],
            );
            match routes.command("record.put", put_p, Some(cmd_id)).await {
                Ok(_) => {
                    archived_ids.push(aid.clone());
                    break;
                }
                Err(err) if err.code == "database_conflict" => continue,
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            }
        }
    }

    if !archived_ids.is_empty() {
        routes.office_reports.invalidate(Some(owner));
        routes.notify_attention_changed(owner, "bulk_archive_failed_workers");
    }

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "ok": true,
            "archivedCount": archived_ids.len(),
            "alreadyArchivedCount": already_archived_count,
            "skippedLiveCount": skipped_live_count,
            "assignmentIds": archived_ids,
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_retry_failed_worker(
    routes: &NativeRoutes,
    owner: i64,
    assignment_id: &str,
    project_path_raw: &str,
    coord_conv_opt: Option<&str>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = normalize_project_path(project_path_raw);
    if norm_project.is_empty() {
        return v4_bad_request(method, "projectPath is required", path, request_id);
    }
    let record_opt = match find_owned_worker_assignment(routes, owner, assignment_id).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let bound_coord = projects::coordinator_conversation_id(routes, owner, &norm_project).await;
    let coord_id = coord_conv_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            record_opt.as_ref().and_then(|(_, val, _)| {
                val.get("parent_conversation_id")
                    .or_else(|| val.get("parentConversationId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        })
        .or(bound_coord.clone());
    let Some(coord_id) = coord_id else {
        return v4_not_found(
            method,
            "Bound coordinator for project not found",
            path,
            request_id,
        );
    };
    if let Some(ref expected_coord) = bound_coord {
        if *expected_coord != coord_id {
            return v4_forbidden(
                method,
                "Coordinator conversation does not match the bound project",
                path,
                request_id,
            );
        }
    } else if record_opt.is_none() {
        return v4_not_found(
            method,
            "Project coordinator binding not found for owner",
            path,
            request_id,
        );
    }

    let Some(port) = routes.dispatch_effects() else {
        return v4_service_unavailable(
            method,
            "Coordinator wake port is unavailable in this host process",
            path,
            request_id,
        );
    };
    let title = record_opt
        .as_ref()
        .and_then(|(_, val, _)| val.get("title").and_then(Value::as_str))
        .unwrap_or("");
    let err_summary = record_opt
        .as_ref()
        .map(|(_, val, _)| extract_worker_error_summary(val))
        .unwrap_or_default();
    let directive = format!(
        "[Owner Retry Request · assignment_id={assignment_id}]\nProject: {norm_project}\nTitle: {}\nLast error: {}\nAction required: Inspect failed assignment `{assignment_id}` and retry/rework it (or resolve the blocking precondition before re-dispatching).",
        if title.is_empty() { "(untitled)" } else { title },
        if err_summary.is_empty() { "(none recorded)" } else { err_summary.as_str() },
    );
    let now_ms = now_millis();
    let wake_key = format!(
        "owner-retry-worker:{}:{now_ms}",
        &sha256_hex(format!("{assignment_id}:{request_id}").as_bytes())[..12]
    );
    let wake_project = norm_project.clone();
    let wake_conv = coord_id.clone();
    let wake_key_owned = wake_key.clone();
    let directive_owned = directive;
    match crate::spawn_blocking(move || {
        port.wake_coordinator(
            owner,
            &wake_project,
            &wake_conv,
            &wake_key_owned,
            &directive_owned,
        )
    })
    .await
    {
        Ok(Ok(outcome)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &norm_project,
                &coord_id,
                &wake_key,
                outcome.as_str(),
                "owner_retry_failed_worker",
                None,
            );
            routes.notify_attention_changed(owner, "retry_failed_worker");
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "woke": true,
                    "outcome": outcome.as_str(),
                    "assignmentId": assignment_id,
                    "projectPath": norm_project,
                    "coordinatorConversationId": coord_id,
                    "wakeKey": wake_key,
                }),
                request_id,
            )
        }
        Ok(Err(err)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &norm_project,
                &coord_id,
                &wake_key,
                "error",
                "owner_retry_failed_worker",
                Some(&err),
            );
            v4_internal_error(
                method,
                &format!("Failed to wake Coordinator: {err}"),
                path,
                request_id,
            )
        }
        Err(err) => v4_internal_error(
            method,
            &format!("Coordinator wake task failed: {err}"),
            path,
            request_id,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_revive_lead(
    routes: &NativeRoutes,
    owner: i64,
    project_path_opt: Option<&str>,
    conv_id_opt: Option<&str>,
    reason_opt: Option<&str>,
    method: &Method,
    path: &str,
    fwd_headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = project_path_opt
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let reason = reason_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Owner triggered revive_lead from Operations Center");

    if let Some(ref proj) = norm_project {
        let fwd_body = serde_json::to_vec(&json!({
            "path": proj,
            "mode": "all",
            "reason": reason,
        }))
        .unwrap_or_default();
        if let Some(resp) = projects::handle(
            routes,
            method,
            "/api/v4/project/coordination/progress/revive",
            None,
            fwd_headers,
            &fwd_body,
            principal,
            request_id,
        )
        .await
        {
            if resp.status().is_success() {
                let (parts, body) = resp.into_parts();
                if let Ok(collected) = http_body_util::BodyExt::collect(body).await {
                    let bytes = collected.to_bytes();
                    let woke = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v.pointer("/data/woke").and_then(Value::as_bool))
                        .unwrap_or(false);
                    if woke {
                        routes.notify_attention_changed(owner, "revive_lead");
                        return Response::from_parts(parts, crate::full_body(bytes));
                    }
                }
            }
        }
    }

    // Fallback when board-only progress revive found no pending board task (e.g. Global Router,
    // Watchdog, unread inbox, or queued work): wake the verified owned lead directly.
    let target_project = if let Some(proj) = norm_project {
        proj
    } else if let Some(cid) = conv_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
        let mut q = Map::new();
        q.insert("conv_id".to_owned(), Value::String(cid.to_owned()));
        q.insert("user_id".to_owned(), Value::from(owner));
        q.insert("derive_messages".to_owned(), Value::Bool(false));
        match routes.query("conversation.get", q).await {
            Ok(doc) => doc
                .pointer("/metadata/settings/projectPath")
                .or_else(|| doc.pointer("/settings/projectPath"))
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .unwrap_or_default(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    } else {
        return v4_bad_request(
            method,
            "projectPath or conversationId is required",
            path,
            request_id,
        );
    };
    if target_project.is_empty() {
        return v4_not_found(method, "Lead project binding not found", path, request_id);
    }
    let bound_conv = projects::coordinator_conversation_id(routes, owner, &target_project).await;
    let Some(target_conv) = bound_conv else {
        return v4_not_found(method, "Bound coordinator not found", path, request_id);
    };
    if let Some(requested_conv) = conv_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
        if requested_conv != target_conv {
            return v4_forbidden(
                method,
                "conversationId does not match the bound lead for projectPath",
                path,
                request_id,
            );
        }
    }
    let Some(port) = routes.dispatch_effects() else {
        return v4_service_unavailable(
            method,
            "Coordinator wake port is unavailable in this host process",
            path,
            request_id,
        );
    };
    let now_ms = now_millis();
    let wake_key = format!(
        "owner-revive-lead:{}:{now_ms}",
        &sha256_hex(format!("{target_conv}:{request_id}").as_bytes())[..12]
    );
    let directive = format!(
        "[Owner Revive Lead]\nProject: {target_project}\nConversation: {target_conv}\nReason: {reason}\nAction required: Inspect your task board, inbox, failed workers, and queued work, then proceed."
    );
    let wake_project = target_project.clone();
    let wake_conv = target_conv.clone();
    let wake_key_owned = wake_key.clone();
    match crate::spawn_blocking(move || {
        port.wake_coordinator(
            owner,
            &wake_project,
            &wake_conv,
            &wake_key_owned,
            &directive,
        )
    })
    .await
    {
        Ok(Ok(outcome)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &target_project,
                &target_conv,
                &wake_key,
                outcome.as_str(),
                "owner_revive_lead",
                None,
            );
            routes.notify_attention_changed(owner, "revive_lead");
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "woke": true,
                    "disposition": "woken",
                    "outcome": outcome.as_str(),
                    "conversationId": target_conv,
                    "projectPath": target_project,
                    "wakeKey": wake_key,
                }),
                request_id,
            )
        }
        Ok(Err(err)) => {
            crate::project_dispatch_service::record_coordinator_wake_attempt(
                routes,
                owner,
                &target_project,
                &target_conv,
                &wake_key,
                "error",
                "owner_revive_lead",
                Some(&err),
            );
            v4_internal_error(
                method,
                &format!("Failed to wake Lead: {err}"),
                path,
                request_id,
            )
        }
        Err(err) => v4_internal_error(
            method,
            &format!("Lead wake task failed: {err}"),
            path,
            request_id,
        ),
    }
}

fn extract_overlapping_paths(details: &[Value]) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in details {
        if let Some(s) = entry.as_str() {
            let p = s.split(':').next().unwrap_or(s).trim();
            if !p.is_empty() {
                paths.push(p.to_owned());
            }
        }
    }
    paths
}

async fn handle_sync_integration_branch(
    routes: &NativeRoutes,
    owner: i64,
    project_path_raw: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let norm_project = normalize_project_path(project_path_raw);
    if norm_project.is_empty() {
        return v4_bad_request(method, "projectPath is required", path, request_id);
    }
    if projects::coordinator_conversation_id(routes, owner, &norm_project)
        .await
        .is_none()
    {
        return v4_forbidden(
            method,
            "Project path is not bound to this owner",
            path,
            request_id,
        );
    }
    let proj_clone = norm_project.clone();
    let sync_result = crate::spawn_blocking(move || {
        let root = Path::new(&proj_clone);
        if !root.is_dir() || !root.join(".git").exists() {
            return Err((
                "not_git_repo",
                "Project path is not a Git repository".to_owned(),
            ));
        }
        let ahead_refs = tofu_project::git_landing_engine::list_ahead_integration_refs(root)
            .map_err(|e| ("git_failed", format!("Failed to inspect integration refs: {e}")))?;
        let ahead_branches: Vec<String> = ahead_refs
            .iter()
            .filter_map(|row| row.get("integrationRef").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        if ahead_branches.is_empty() {
            return Ok(json!({
                "ok": true,
                "synced": false,
                "status": "up_to_date",
                "projectPath": proj_clone,
                "landed": [],
                "remainingAhead": 0,
            }));
        }
        let env: HashMap<String, String> = std::env::vars().collect();
        let mut landed: Vec<Value> = Vec::new();
        for branch in &ahead_branches {
            match tofu_project::git_landing_engine::sync_integration_ref_to_checkout_with_env(
                root, branch, &env,
            ) {
                Ok(val) => {
                    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
                    if status == "checkout_conflict" || status == "refused" {
                        let reason = val
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("local edits overlap the landing")
                            .to_owned();
                        let overlapping_paths: Vec<String> = val
                            .get("overlappingPaths")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let details = val
                            .get("paths")
                            .or_else(|| val.get("details"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let overlapping_paths = if overlapping_paths.is_empty() {
                            extract_overlapping_paths(&details)
                        } else {
                            overlapping_paths
                        };
                        let recovery = val
                            .get("advice")
                            .or_else(|| val.get("recovery"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        return Ok(json!({
                            "ok": false,
                            "synced": false,
                            "status": "CheckoutConflict",
                            "code": "CheckoutConflict",
                            "error": "CheckoutConflict",
                            "projectPath": proj_clone,
                            "branch": branch,
                            "integrationRef": branch,
                            "aheadCount": val.get("aheadCount").and_then(Value::as_u64).unwrap_or(0),
                            "reason": reason,
                            "overlappingPaths": overlapping_paths,
                            "details": details,
                            "recovery": recovery,
                            "landed": landed,
                        }));
                    }
                    landed.push(json!({
                        "branch": branch,
                        "result": val,
                    }));
                }
                Err(tofu_project::ProjectError::PublicationRefused { reason, recovery }) => {
                    return Ok(json!({
                        "ok": false,
                        "synced": false,
                        "status": "CheckoutConflict",
                        "code": "CheckoutConflict",
                        "error": "CheckoutConflict",
                        "projectPath": proj_clone,
                        "branch": branch,
                        "reason": reason,
                        "overlappingPaths": [],
                        "recovery": recovery,
                        "landed": landed,
                    }));
                }
                Err(tofu_project::ProjectError::WorkspaceBusy(reason)) => {
                    return Ok(json!({
                        "ok": false,
                        "synced": false,
                        "status": "CheckoutConflict",
                        "code": "CheckoutConflict",
                        "error": "CheckoutConflict",
                        "projectPath": proj_clone,
                        "branch": branch,
                        "reason": reason,
                        "overlappingPaths": [],
                        "landed": landed,
                    }));
                }
                Err(err) => {
                    return Err(("landing_failed", err.to_string()));
                }
            }
        }
        let (remaining_ahead, _) = inspect_git_integration_status_sync(&proj_clone);
        Ok(json!({
            "ok": true,
            "synced": true,
            "status": "synced",
            "projectPath": proj_clone,
            "landed": landed,
            "remainingAhead": remaining_ahead,
        }))
    })
    .await;

    match sync_result {
        Ok(Ok(payload)) => {
            if payload.get("synced").and_then(Value::as_bool) == Some(true) {
                routes.notify_attention_changed(owner, "sync_integration_branch");
            }
            v4_json_response(method, StatusCode::OK, &payload, request_id)
        }
        Ok(Err((code, msg))) => {
            v4_problem_with_code(method, StatusCode::CONFLICT, code, &msg, path, request_id)
        }
        Err(err) => v4_internal_error(
            method,
            &format!("Integration sync task failed: {err}"),
            path,
            request_id,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_attention_act(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match require_conversations_owner(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let action = match require_non_empty(&parsed, "action") {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let fallback_idem = format!("attention-act:{request_id}");
    let fwd_headers = headers_with_idempotency(headers, &fallback_idem);

    // Owner-scoped operations & bulk question triage actions (accepting optional `kind`).
    match action {
        "clear_pending_queue" => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return match conversations::clear_pending_queue_items(routes, owner, conv_id).await {
                Ok((removed_count, remaining_active_count)) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "scope": "pending",
                        "conversationId": conv_id,
                        "removedCount": removed_count,
                        "remainingActiveCount": remaining_active_count,
                    }),
                    request_id,
                ),
                Err(err) => v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        "dismiss_question" => {
            let qid = match parsed
                .get("questionId")
                .or_else(|| parsed.get("guidanceId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(v) => v,
                None => return v4_bad_request(method, "questionId is required", path, request_id),
            };
            let conv_id_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason_opt = parsed.get("reason").and_then(Value::as_str);
            return match router::proactive_questions::dismiss_proactive_question_in_conv(
                routes,
                owner,
                qid,
                conv_id_opt,
                reason_opt,
            )
            .await
            {
                Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
                Err(router::proactive_questions::QuestionTriageError::NotFound(msg)) => {
                    v4_not_found(method, &msg, path, request_id)
                }
                Err(router::proactive_questions::QuestionTriageError::Conflict(msg)) => {
                    v4_conflict(method, &msg, path, request_id)
                }
                Err(router::proactive_questions::QuestionTriageError::Storage(err)) => {
                    v4_storage_problem(method, &err, path, request_id, false)
                }
            };
        }
        "bulk_confirm_default" => {
            let qids = match optional_string_list(&parsed, "questionIds") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match router::proactive_questions::bulk_confirm_default_questions(
                routes,
                owner,
                qids.as_deref(),
                conv_id_opt,
            )
            .await
            {
                Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
                Err(err) => v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        "bulk_dismiss_questions" => {
            let qids = match optional_string_list(&parsed, "questionIds") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason_opt = parsed.get("reason").and_then(Value::as_str);
            return match router::proactive_questions::bulk_dismiss_questions(
                routes,
                owner,
                qids.as_deref(),
                conv_id_opt,
                reason_opt,
            )
            .await
            {
                Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
                Err(err) => v4_storage_problem(method, &err, path, request_id, false),
            };
        }
        "retry_failed_worker" => {
            let assignment_id = match require_non_empty(&parsed, "assignmentId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let coord_opt = parsed
                .get("coordinatorConversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return handle_retry_failed_worker(
                routes,
                owner,
                assignment_id,
                project_path,
                coord_opt,
                method,
                path,
                request_id,
            )
            .await;
        }
        "archive_failed_worker" => {
            let assignment_id = match require_non_empty(&parsed, "assignmentId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return handle_archive_failed_worker(
                routes,
                owner,
                assignment_id,
                method,
                path,
                request_id,
            )
            .await;
        }
        "bulk_archive_failed_workers" => {
            let project_opt = parsed
                .get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let ids_opt = match optional_string_list(&parsed, "assignmentIds") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return handle_bulk_archive_failed_workers(
                routes,
                owner,
                project_opt,
                ids_opt.as_deref(),
                method,
                path,
                request_id,
            )
            .await;
        }
        "revive_lead" => {
            let project_opt = parsed
                .get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let conv_opt = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let reason_opt = parsed.get("reason").and_then(Value::as_str);
            return handle_revive_lead(
                routes,
                owner,
                project_opt,
                conv_opt,
                reason_opt,
                method,
                path,
                &fwd_headers,
                principal,
                request_id,
            )
            .await;
        }
        "sync_integration_branch" => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return handle_sync_integration_branch(
                routes,
                owner,
                project_path,
                method,
                path,
                request_id,
            )
            .await;
        }
        _ => {}
    }

    let kind = match require_non_empty(&parsed, "kind") {
        Ok(v) => v,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };

    let resp = match (kind, action) {
        // 1. Answer ask_human / request_user_decision via canonical supervision intervene(answer).
        ("ask_human" | "request_user_decision", "answer") => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let guidance_id = match require_non_empty(&parsed, "guidanceId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let response_text = match require_non_empty(&parsed, "response") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/conversations/{conv_id}/intervene");
            let fwd_body = serde_json::to_vec(&json!({
                "action": "answer",
                "guidance_id": guidance_id,
                "response": response_text,
                "reason": "attention_center_answer",
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Conversation intervene unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 2. Confirm default on non-blocking owner question.
        ("ask_human" | "request_user_decision", "confirm_default") => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let guidance_id = match require_non_empty(&parsed, "guidanceId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_body = serde_json::to_vec(&json!({
                "coordinatorId": conv_id,
                "guidanceId": guidance_id,
            }))
            .unwrap_or_default();
            router::handle(
                routes,
                method,
                "/api/v4/router/questions/confirm-default",
                None,
                &fwd_headers,
                &fwd_body,
                peer_ip,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Confirm default unavailable", path, request_id)
            })
        }
        // 3. Approve / deny live write-approval gate.
        ("write_approval", "approve" | "deny") => {
            let approval_id = match require_non_empty(&parsed, "approvalId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_body = serde_json::to_vec(&json!({
                "approvalId": approval_id,
                "approved": action == "approve",
            }))
            .unwrap_or_default();
            project_workspace::handle(
                routes,
                method,
                "/api/v4/project/write-approval",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| v4_not_found(method, "Write approval unavailable", path, request_id))
        }
        // 4. Send stdin text or EOF to a waiting subprocess.
        ("stdin_request", "send_stdin" | "send_eof") => {
            let stdin_id = match require_non_empty(&parsed, "stdinId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id = parsed
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let input_text = parsed.get("input").and_then(Value::as_str).unwrap_or("");
            let fwd_body = serde_json::to_vec(&json!({
                "stdinId": stdin_id,
                "input": input_text,
                "eof": action == "send_eof",
                "convId": conv_id,
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                "/api/v4/chat/stdin-response",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| v4_not_found(method, "Stdin response unavailable", path, request_id))
        }
        // 5. Explicitly recheck & wake Coordinator for an owner_action or dangling_decision task.
        ("board_owner_action" | "dangling_decision", "recheck") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let task_key = parsed
                .get("taskKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mode = if kind == "dangling_decision" {
                "dangling_decision"
            } else {
                "owner_action"
            };
            let reason = parsed
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if kind == "dangling_decision" {
                    "Owner requested Coordinator to review or unblock dangling decision"
                } else {
                    "Owner confirmed external prerequisite handled; re-check and proceed"
                });
            let mut body_obj = Map::new();
            body_obj.insert("path".to_owned(), json!(project_path));
            body_obj.insert("mode".to_owned(), json!(mode));
            body_obj.insert("reason".to_owned(), json!(reason));
            if let Some(tk) = task_key {
                body_obj.insert("task_keys".to_owned(), json!([tk]));
            }
            let fwd_body = serde_json::to_vec(&Value::Object(body_obj)).unwrap_or_default();
            projects::handle(
                routes,
                method,
                "/api/v4/project/coordination/progress/revive",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Progress revive unavailable", path, request_id)
            })
        }
        // 6. Send direct owner instruction to the owning Coordinator / conversation (bound to task context).
        (
            "board_owner_action" | "dangling_decision" | "overdue_commitment" | "blocked_report"
            | "decision_report",
            "reply",
        ) => {
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let message = match require_non_empty(&parsed, "message") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let task_title = parsed
                .get("taskTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let task_key = parsed
                .get("taskKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let formatted = match (task_title, task_key) {
                (Some(title), Some(key)) => {
                    format!("关于看板任务「{title}」（taskKey: {key}）：\n{message}")
                }
                (Some(title), None) => format!("关于看板任务「{title}」：\n{message}"),
                _ => message.to_owned(),
            };
            let fwd_path = format!("/api/v4/conversations/{conv_id}/intervene");
            let fwd_body = serde_json::to_vec(&json!({
                "action": "steer",
                "message": formatted,
                "reason": "attention_center_owner_reply",
            }))
            .unwrap_or_default();
            conversations::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Conversation intervene unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 7. Resolve a live DAG redline decision.
        ("dag_redline", "resolve") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let decision_id = match require_non_empty(&parsed, "decisionId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let chosen_option_id = match require_non_empty(&parsed, "chosenOptionId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/projects/decisions/{decision_id}/resolve");
            let query = format!(
                "path={}",
                crate::routes::percent_encode_component(project_path)
            );
            let fwd_body = serde_json::to_vec(&json!({
                "chosenOptionId": chosen_option_id,
            }))
            .unwrap_or_default();
            projects::handle(
                routes,
                method,
                &fwd_path,
                Some(&query),
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "DAG decision resolve unavailable", path, request_id)
            })
        }
        // 8. Approve / deny server lifecycle approval (admin scope enforced by config_surface).
        ("lifecycle_approval", "approve" | "deny") => {
            let approval_id = match require_non_empty(&parsed, "approvalId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let fwd_path = format!("/api/v4/update/lifecycle-approvals/{approval_id}/decide");
            let fwd_body = serde_json::to_vec(&json!({
                "decision": if action == "approve" { "approve" } else { "deny" },
            }))
            .unwrap_or_default();
            config_surface::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                &fwd_body,
                peer_ip,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Lifecycle approval decide unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 9. Approve / discard channel outbox draft.
        ("outbox_draft", "approve" | "discard") => {
            let item_id = match require_non_empty(&parsed, "itemId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let suffix = if action == "approve" {
                "approve"
            } else {
                "discard"
            };
            let fwd_path = format!("/api/v4/channels/outbox/{item_id}/{suffix}");
            channels::handle(
                routes,
                method,
                &fwd_path,
                None,
                &fwd_headers,
                b"{}",
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(
                    method,
                    "Channel outbox action unavailable",
                    path,
                    request_id,
                )
            })
        }
        // 10. Mark unread coordinator report as read.
        ("blocked_report" | "decision_report" | "delivery_report", "mark_read") => {
            let project_path = match require_non_empty(&parsed, "projectPath") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let conv_id = match require_non_empty(&parsed, "conversationId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let turn_id = match require_non_empty(&parsed, "turnId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            let binding_rev = parsed
                .get("bindingRevision")
                .and_then(is_strict_int)
                .unwrap_or(0);
            let fwd_body = serde_json::to_vec(&json!({
                "path": project_path,
                "conversationId": conv_id,
                "bindingRevision": binding_rev,
                "turnId": turn_id,
            }))
            .unwrap_or_default();
            projects::handle(
                routes,
                method,
                "/api/v4/project/coordination/reports/read",
                None,
                &fwd_headers,
                &fwd_body,
                principal,
                request_id,
            )
            .await
            .unwrap_or_else(|| {
                v4_not_found(method, "Report mark-read unavailable", path, request_id)
            })
        }
        // 11. Acknowledge durable owner-attention record (`router.owner.attention.v1`).
        ("owner_attention_record", "acknowledge") => {
            let record_id = match require_non_empty(&parsed, "recordId") {
                Ok(v) => v,
                Err(msg) => return v4_bad_request(method, &msg, path, request_id),
            };
            return acknowledge_owner_attention_record(
                routes, owner, record_id, method, path, request_id,
            )
            .await;
        }
        _ => {
            return v4_bad_request(
                method,
                &format!("Unsupported attention action ({kind}, {action})"),
                path,
                request_id,
            );
        }
    };

    if resp.status().is_success() {
        routes.notify_attention_changed(owner, kind);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};
    use tofu_turn_lifecycle::task_history::progress_head_key;

    fn test_auth(owner: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: format!("test-key-{owner}"),
            name: "test".to_owned(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: format!("acct-{owner}"),
            tenant_id: None,
        }
    }

    struct MockAttentionStore {
        records: Mutex<HashMap<(String, String), (Value, i64)>>,
        active_jobs: Mutex<Vec<Value>>,
        snapshots: Mutex<HashMap<String, Value>>,
        conversations: Mutex<HashMap<String, Value>>,
        queues: Mutex<HashMap<String, Vec<Value>>>,
    }

    impl MockAttentionStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                active_jobs: Mutex::new(Vec::new()),
                snapshots: Mutex::new(HashMap::new()),
                conversations: Mutex::new(HashMap::new()),
                queues: Mutex::new(HashMap::new()),
            }
        }

        fn put_queue(&self, conv_id: &str, rows: Vec<Value>) {
            self.queues.lock().unwrap().insert(conv_id.to_owned(), rows);
        }

        fn put_record(&self, ns: &str, key: &str, value: Value, version: i64) {
            self.records
                .lock()
                .unwrap()
                .insert((ns.to_owned(), key.to_owned()), (value, version));
        }

        fn put_conv(&self, id: &str, title: &str, project_path: Option<&str>) {
            let mut settings = Map::new();
            if let Some(pp) = project_path {
                settings.insert("projectPath".to_owned(), json!(pp));
            }
            self.conversations.lock().unwrap().insert(
                id.to_owned(),
                json!({
                    "metadata": {
                        "id": id,
                        "title": title,
                        "settings": Value::Object(settings),
                    }
                }),
            );
        }
    }

    impl ApiStoragePort for MockAttentionStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after_key = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut rows: Vec<(String, Value, i64)> = self
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((rns, rkey), _)| {
                            rns == ns
                                && rkey.starts_with(prefix)
                                && (after_key.is_empty() || rkey.as_str() > after_key)
                        })
                        .map(|((_, k), (v, ver))| (k.clone(), v.clone(), *ver))
                        .collect();
                    rows.sort_by(|a, b| a.0.cmp(&b.0));
                    Ok(Value::Array(
                        rows.into_iter()
                            .map(|(k, v, ver)| json!({ "key": k, "value": v, "version": ver }))
                            .collect(),
                    ))
                }
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .records
                        .lock()
                        .unwrap()
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(v, ver)| json!({ "key": key, "value": v, "version": ver }))
                        .unwrap_or(Value::Null))
                }
                "worker_job.active.list" => {
                    Ok(Value::Array(self.active_jobs.lock().unwrap().clone()))
                }
                "turn.sync.snapshot" => {
                    let cid = payload
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Ok(self
                        .snapshots
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or_else(|| json!({ "turns": [] })))
                }
                "conversation.get" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .conversations
                        .lock()
                        .unwrap()
                        .get(cid)
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                "queue.list" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    Ok(Value::Array(
                        self.queues
                            .lock()
                            .unwrap()
                            .get(cid)
                            .cloned()
                            .unwrap_or_default(),
                    ))
                }
                "queue.conversations.list_all" => {
                    let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(1);
                    let rows: Vec<Value> = self
                        .queues
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(_, list)| !list.is_empty())
                        .map(|(cid, _)| json!({ "userId": owner, "convId": cid }))
                        .collect();
                    Ok(json!({ "conversations": rows }))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "record.put" {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut map = self.records.lock().unwrap();
                let next_ver = map
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map(|(_, v)| v + 1)
                    .unwrap_or(1);
                map.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                return Ok(json!({ "version": next_ver }));
            }
            if operation == "queue.remove" {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                let qid = payload
                    .get("queue_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut queues = self.queues.lock().unwrap();
                let removed = if let Some(list) = queues.get_mut(cid) {
                    let before = list.len();
                    list.retain(|row| row.get("queueId").and_then(Value::as_str) != Some(qid));
                    list.len() < before
                } else {
                    false
                };
                return Ok(json!({ "removed": removed }));
            }
            Ok(json!({ "ok": true }))
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn attention_read_aggregates_dedups_and_classifies_owner_action_and_empty_turn_questions()
    {
        let store = Arc::new(MockAttentionStore::new());
        let owner = 1i64;
        let proj = "/workspace/ToFu";
        let coord_id = "coord-tofu";
        let chat_id = "chat-personal-1";

        store.put_conv(coord_id, "ToFu Lead", Some(proj));
        store.put_conv(chat_id, "Personal Debug Chat", None);

        // Bind project coordinator.
        let digest = sha256_hex(proj.as_bytes());
        store.put_record(
            "project.coordination.binding.v1",
            &format!("{owner}:{digest}"),
            json!({
                "user_id": owner,
                "projectPath": proj,
                "conversationId": coord_id,
            }),
            2,
        );

        // Open request_user_decision with empty turnId (legacy bug: previously dropped!).
        store.put_record(
            router::QUESTIONS_NAMESPACE,
            &format!("{owner}:{coord_id}:hg_legacy123"),
            json!({
                "owner": owner,
                "guidanceId": "hg_legacy123",
                "coordinatorId": coord_id,
                "projectPath": proj,
                "turnId": "",
                "question": "Keep legacy cache format?",
                "recommendation": "Option A",
                "options": ["Option A", "Option B"],
                "blocking": false,
                "status": "open",
                "createdAt": "2026-12-21T03:00:00Z",
                "createdAtMs": 1_797_822_000_000i64,
            }),
            1,
        );

        // Board with 1 owner_decision referencing hg_legacy123 (must merge, zero duplicate!),
        // 1 needs_external_resource requiring owner action (must classify as owner_action!),
        // and 1 dangling_decision (must classify as exception!).
        let head_key = progress_head_key(owner as u64, proj);
        store.put_record(
            "project.coordinator.progress.v1",
            &head_key,
            json!({
                "scope": {
                    "owner": owner,
                    "projectPath": proj,
                    "coordinatorId": coord_id,
                    "bindingRevision": 2,
                },
                "taskKeys": [
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "cccccccccccccccccccccccccccccccc"
                ],
                "board": {
                    "revision": 9,
                    "summary": "Waiting on owner",
                    "updatedAt": 1_797_824_000_000i64,
                    "tasks": [
                        {
                            "title": "Cache format choice",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_owner_decision",
                                "questionId": "hg_legacy123",
                                "question": "Keep legacy cache format?"
                            }
                        },
                        {
                            "title": "Fix P0 cost branch landing",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_external_resource",
                                "resource": "26 overlapping uncommitted edits in canonical checkout",
                                "check": "git status --porcelain overlap == 0",
                                "ownerAction": "请 owner 提交或移走主工作区重叠改动（或确认放弃）"
                            }
                        },
                        {
                            "title": "Ghost decision row",
                            "status": "pending",
                            "blocker": {
                                "kind": "needs_owner_decision",
                                "questionId": "hg_gone",
                                "question": "Does not exist"
                            }
                        }
                    ]
                }
            }),
            1,
        );

        // Active personal chat with a live blocking ask_human gate and a live stdin gate.
        store.active_jobs.lock().unwrap().push(json!({
            "userId": owner,
            "conversationId": chat_id,
            "taskId": "task-1",
            "status": "running",
        }));
        store.snapshots.lock().unwrap().insert(
            chat_id.to_owned(),
            json!({
                "turns": [
                    {
                        "turnId": "turn-live-1",
                        "ordinal": 3,
                        "status": "running",
                        "createdAt": 1_797_824_100_000i64,
                        "projection": {
                            "toolRounds": [
                                {
                                    "toolName": "ask_human",
                                    "status": "awaiting_human",
                                    "guidanceId": "hg_chat_live",
                                    "guidanceQuestion": "Run full migration now?",
                                    "guidanceType": "choice",
                                    "guidanceOptions": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}]
                                },
                                {
                                    "toolName": "run_command",
                                    "status": "awaiting_stdin",
                                    "stdinId": "stdin-42",
                                    "stdinPrompt": "Enter passphrase:"
                                }
                            ]
                        }
                    }
                ]
            }),
        );

        // Outbox draft + open durable owner-attention record.
        store.put_record(
            CHANNELS_NAMESPACE,
            &format!("u{owner}/outbox/draft-1"),
            json!({
                "id": "draft-1",
                "state": "draft",
                "thread": "dx/group-1",
                "text": "Release notes ready to post",
                "createdAtMs": 1_797_824_200_000i64,
            }),
            1,
        );
        store.put_record(
            OWNER_ATTENTION_NAMESPACE,
            &format!("{owner}:attn-term-1"),
            json!({
                "id": "attn-term-1",
                "owner": owner,
                "kind": "board_terminal_without_delivery",
                "projectPath": proj,
                "coordinatorId": coord_id,
                "terminalTaskCount": 2,
                "tasks": [{"title": "Ship fix", "status": "completed"}],
                "createdAtMs": 1_797_824_300_000i64,
                "status": "open",
            }),
            1,
        );

        let routes = NativeRoutes::with_store(store.clone());
        let auth = test_auth(owner, &["conversations", "chat"]);
        let resp = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&auth),
            "req-1",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        let data = &body["data"];
        let items = data["items"].as_array().unwrap();

        // Expected items (in tier order):
        // blocking_gate: ask_human (hg_chat_live), stdin_request (stdin-42) -> 2
        // decision: merged request_user_decision (hg_legacy123 + taskKey aaaa...), outbox_draft -> 2
        // owner_action: Fix P0 cost branch landing (bbbb...) -> 1
        // exception: Ghost decision row (dangling_decision) -> 1
        // deliverable: attn-term-1 (owner_attention_record) -> 1
        assert_eq!(data["counts"]["blockingGate"], json!(2), "{data}");
        assert_eq!(data["counts"]["decision"], json!(2), "{data}");
        assert_eq!(data["counts"]["ownerAction"], json!(1), "{data}");
        assert_eq!(data["counts"]["exception"], json!(1), "{data}");
        assert_eq!(data["counts"]["deliverable"], json!(1), "{data}");
        assert_eq!(data["counts"]["actionRequired"], json!(5), "{data}");
        assert_eq!(data["counts"]["updates"], json!(2), "{data}");
        assert_eq!(items.len(), 7, "{data}");

        // Verify legacy empty-turnId question merged with board taskKey (zero duplicate!).
        let merged_q = items
            .iter()
            .find(|it| it["id"] == "att:question:coord-tofu:hg_legacy123")
            .expect("merged question must be present");
        assert_eq!(
            merged_q["source"]["taskKey"],
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(merged_q["recommendation"], json!("Option A"));
        assert_eq!(merged_q["createdAt"], json!(1_797_822_000_000i64));

        // Verify owner_action carries structured fields separately (human-first, check separate!).
        let oa = items
            .iter()
            .find(|it| it["kind"] == "board_owner_action")
            .expect("owner_action card must exist");
        assert_eq!(oa["tier"], json!("owner_action"));
        assert_eq!(oa["headline"], json!("Fix P0 cost branch landing"));
        assert_eq!(
            oa["whatToDo"],
            json!("请 owner 提交或移走主工作区重叠改动（或确认放弃）")
        );
        assert_eq!(
            oa["checkCondition"],
            json!("git status --porcelain overlap == 0")
        );

        // Verify acknowledging owner_attention_record resolves it cleanly.
        let ack_body = serde_json::to_vec(&json!({
            "kind": "owner_attention_record",
            "action": "acknowledge",
            "recordId": "attn-term-1",
        }))
        .unwrap();
        let mut ack_headers = HeaderMap::new();
        ack_headers.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let ack_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &ack_headers,
            &ack_body,
            None,
            Some(&auth),
            "req-2",
        )
        .await
        .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK);

        // Re-read attention: deliverable count drops to 0.
        let resp2 = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&auth),
            "req-3",
        )
        .await
        .unwrap();
        let data2 = &read_json(resp2).await["data"];
        assert_eq!(data2["counts"]["deliverable"], json!(0));
    }

    #[tokio::test]
    async fn attention_enforces_auth_and_scope_fail_closed() {
        let store = Arc::new(MockAttentionStore::new());
        let routes = NativeRoutes::with_store(store);

        // Unauthenticated -> 401
        let unauth = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            None,
            "req-u1",
        )
        .await
        .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Missing conversations scope -> 403
        let no_scope = test_auth(1, &["capabilities"]);
        let forbidden = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&no_scope),
            "req-u2",
        )
        .await
        .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    }

    struct RecordingWakePort {
        wakes: Mutex<Vec<(i64, String, String, String, String)>>,
    }

    impl crate::project_dispatch_service::DispatchEffectPort for RecordingWakePort {
        fn abort_worker(
            &self,
            _owner_user_id: i64,
            _project_path: &str,
            _command: &tofu_project::dag_pump::AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn spawn_worker(
            &self,
            _owner_user_id: i64,
            _project_path: &str,
            _command: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn wake_coordinator(
            &self,
            owner: i64,
            project: &str,
            conversation: &str,
            key: &str,
            brief: &str,
        ) -> Result<crate::project_dispatch_service::CoordinatorWakeOutcome, String> {
            self.wakes.lock().unwrap().push((
                owner,
                project.to_owned(),
                conversation.to_owned(),
                key.to_owned(),
                brief.to_owned(),
            ));
            Ok(crate::project_dispatch_service::CoordinatorWakeOutcome::Queued)
        }
    }

    #[tokio::test]
    async fn attention_read_emits_frozen_operations_contract_and_act_handles_all_8_operations() {
        let store = Arc::new(MockAttentionStore::new());
        let wake_port = Arc::new(RecordingWakePort {
            wakes: Mutex::new(Vec::new()),
        });
        let data_dir = tempfile::tempdir().unwrap();
        let owner = 1i64;
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(data_dir.path())
            .with_dispatch_effects(wake_port.clone());

        let router_home = router::router_home_location(&routes, owner);
        let watchdog_home = router::watchdog_location(&routes, owner);
        let proj = "/workspace/proj-ops";

        store.put_conv("coord-router", "Global Router", Some(&router_home));
        store.put_conv("coord-watchdog", "Watchdog", Some(&watchdog_home));
        store.put_conv("coord-proj", "Ops Project Lead", Some(proj));
        store.put_conv("chat-jammed", "User Chat", None);

        for (p, cid) in [
            (router_home.as_str(), "coord-router"),
            (watchdog_home.as_str(), "coord-watchdog"),
            (proj, "coord-proj"),
        ] {
            store.put_record(
                "project.coordination.binding.v1",
                &format!("{owner}:{}", sha256_hex(p.as_bytes())),
                json!({ "user_id": owner, "projectPath": p, "conversationId": cid }),
                1,
            );
        }

        // Seed Global Router queue backlog: 1 running head + 3 watch + 2 worker_settled + 2 unread inbox items.
        store.active_jobs.lock().unwrap().push(json!({
            "userId": owner,
            "conversationId": "coord-router",
            "taskId": "conversation-attempt:att-router-head",
            "status": "running",
        }));
        store.put_queue(
            "coord-router",
            vec![
                json!({"queueId": "q-head", "attemptId": "att-router-head", "kind": "real", "text": "active head"}),
                json!({"queueId": "cw-wake:1", "kind": "peer_msg", "text": "[Conversation Watch Event: idle]"}),
                json!({"queueId": "cw-wake:2", "kind": "peer_msg", "text": "[Conversation Watch Event: idle]"}),
                json!({"queueId": "cw-wake:3", "kind": "peer_msg", "text": "[Conversation Watch Event: idle]"}),
                json!({"queueId": "q-ws-1", "kind": "peer_msg", "text": "[Worker Settlement Notice · assignment_id=a1]"}),
                json!({"queueId": "q-ws-2", "kind": "peer_msg", "text": "[Worker Settlement Notice · assignment_id=a2]"}),
            ],
        );
        store.put_record(
            LEAD_INBOX_NAMESPACE,
            &format!("{owner}:coord-router:inb-1"),
            json!({"owner": owner, "coordinatorId": "coord-router", "status": "unread"}),
            1,
        );
        store.put_record(
            LEAD_INBOX_NAMESPACE,
            &format!("{owner}:coord-router:inb-2"),
            json!({"owner": owner, "coordinatorId": "coord-router", "status": "unread"}),
            1,
        );

        // Seed worker failures (1 merge_failed, 1 empty_settlement, 1 already dismissed that must not appear).
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-merge-1"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-merge-1",
                "worker_conversation_id": "worker-m1",
                "parent_conversation_id": "coord-proj",
                "project_path": proj,
                "title": "Fix landing conflict",
                "status": "failed",
                "error": "local edits overlap the landing on src/lib.rs",
                "updated_at_ms": 1_797_800_000_200i64,
            }),
            1,
        );
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-empty-2"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-empty-2",
                "worker_conversation_id": "worker-e2",
                "parent_conversation_id": "coord-proj",
                "project_path": proj,
                "title": "Audit metrics",
                "status": "failed",
                "error": "empty settlement after 0 rounds",
                "updated_at_ms": 1_797_800_000_100i64,
            }),
            1,
        );
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-archived-3"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-archived-3",
                "worker_conversation_id": "worker-a3",
                "parent_conversation_id": "coord-proj",
                "project_path": proj,
                "title": "Already archived",
                "status": "failed",
                "review_status": "dismissed",
                "updated_at_ms": 1_797_800_000_300i64,
            }),
            2,
        );

        // Seed 2 non-blocking questions for bulk triage + dismiss.
        store.put_record(
            router::QUESTIONS_NAMESPACE,
            &format!("{owner}:coord-proj:q-triage-1"),
            json!({
                "owner": owner,
                "coordinatorId": "coord-proj",
                "guidanceId": "q-triage-1",
                "projectPath": proj,
                "blocking": false,
                "status": "open",
                "question": "Use default timeout?",
                "recommendation": "Yes",
            }),
            1,
        );
        store.put_record(
            router::QUESTIONS_NAMESPACE,
            &format!("{owner}:coord-proj:q-triage-2"),
            json!({
                "owner": owner,
                "coordinatorId": "coord-proj",
                "guidanceId": "q-triage-2",
                "projectPath": proj,
                "blocking": false,
                "status": "open",
                "question": "Keep extra debug log?",
            }),
            1,
        );

        // 1. Verify GET /api/v4/attention operations wire contract.
        let auth = test_auth(owner, &["conversations", "chat"]);
        let resp = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&auth),
            "req-ops-read",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_json(resp).await;
        let ops = &body["data"]["operations"];

        let leads = ops["leads"].as_array().expect("operations.leads");
        assert_eq!(leads.len(), 3);
        let router_lead = &leads[0];
        assert_eq!(router_lead["conversationId"], json!("coord-router"));
        assert_eq!(router_lead["role"], json!("global_router"));
        assert_eq!(router_lead["phase"], json!("queue_jammed"));
        assert_eq!(router_lead["queueDepth"], json!(6));
        assert_eq!(router_lead["inboxUnreadCount"], json!(2));
        assert_eq!(
            router_lead["availableActions"],
            json!(["clear_pending_queue"])
        );
        assert_eq!(
            router_lead["queueBreakdown"],
            json!([
                {"kind": "watch", "count": 3},
                {"kind": "worker_settled", "count": 2},
                {"kind": "human", "count": 1}
            ])
        );

        let wd_lead = &leads[1];
        assert_eq!(wd_lead["role"], json!("watchdog"));
        assert_eq!(wd_lead["phase"], json!("idle_clean"));

        let proj_lead = &leads[2];
        assert_eq!(proj_lead["role"], json!("project_coordinator"));
        assert_eq!(proj_lead["phase"], json!("blocked_dirty_checkout"));
        assert_eq!(proj_lead["dirtyCheckout"], json!(true));
        assert_eq!(proj_lead["failedWorkers"], json!(2));
        assert_eq!(proj_lead["openQuestions"], json!(2));
        assert_eq!(proj_lead["integrationAhead"], json!(0));
        assert_eq!(proj_lead["availableActions"], json!(["revive_lead"]));

        let failures = ops["workerFailures"]
            .as_array()
            .expect("operations.workerFailures");
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0]["assignmentId"], json!("asgn-merge-1"));
        assert_eq!(failures[0]["workerConversationId"], json!("worker-m1"));
        assert_eq!(
            failures[0]["coordinatorConversationId"],
            json!("coord-proj")
        );
        assert_eq!(failures[0]["projectPath"], json!(proj));
        assert_eq!(failures[0]["status"], json!("failed"));
        assert_eq!(failures[0]["errorClass"], json!("merge_failed"));
        assert_eq!(failures[1]["assignmentId"], json!("asgn-empty-2"));
        assert_eq!(failures[1]["errorClass"], json!("empty_settlement"));

        let backlogs = ops["queueBacklogs"]
            .as_array()
            .expect("operations.queueBacklogs");
        assert_eq!(backlogs.len(), 1);
        assert_eq!(backlogs[0]["conversationId"], json!("coord-router"));
        assert_eq!(backlogs[0]["role"], json!("global_router"));
        assert_eq!(backlogs[0]["queueDepth"], json!(6));
        assert_eq!(backlogs[0]["inboxUnreadCount"], json!(2));
        assert_eq!(backlogs[0]["headStatus"], json!("running"));

        // 2. Act: clear_pending_queue (without `kind`).
        let mut json_hdrs = HeaderMap::new();
        json_hdrs.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let clear_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "clear_pending_queue",
                "conversationId": "coord-router"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-clear",
        )
        .await
        .unwrap();
        assert_eq!(clear_resp.status(), StatusCode::OK);
        let clear_data = &read_json(clear_resp).await["data"];
        assert_eq!(clear_data["ok"], json!(true));
        assert_eq!(clear_data["scope"], json!("pending"));
        assert_eq!(clear_data["removedCount"], json!(5));
        assert_eq!(clear_data["remainingActiveCount"], json!(1));

        // 3. Act: bulk_confirm_default confirms q-triage-1 and skips q-triage-2.
        let bc_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "bulk_confirm_default",
                "conversationId": "coord-proj"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-bc",
        )
        .await
        .unwrap();
        assert_eq!(bc_resp.status(), StatusCode::OK);
        let bc_data = &read_json(bc_resp).await["data"];
        assert_eq!(bc_data["confirmedCount"], json!(1));
        assert_eq!(bc_data["skippedCount"], json!(1));

        // 4. Act: dismiss_question dismisses q-triage-2.
        let dq_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "dismiss_question",
                "questionId": "q-triage-2",
                "conversationId": "coord-proj",
                "reason": "no_longer_needed"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-dq",
        )
        .await
        .unwrap();
        assert_eq!(dq_resp.status(), StatusCode::OK);
        assert_eq!(
            read_json(dq_resp).await["data"]["status"],
            json!("dismissed")
        );

        // 5. Act: bulk_dismiss_questions with empty open set returns 0 dismissed.
        let bd_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "bulk_dismiss_questions",
                "conversationId": "coord-proj"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-bd",
        )
        .await
        .unwrap();
        assert_eq!(bd_resp.status(), StatusCode::OK);
        assert_eq!(read_json(bd_resp).await["data"]["dismissedCount"], json!(0));

        // 6. Act: retry_failed_worker wakes coordinator via DispatchEffectPort.
        let retry_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "retry_failed_worker",
                "assignmentId": "asgn-merge-1",
                "projectPath": proj,
                "coordinatorConversationId": "coord-proj"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-retry",
        )
        .await
        .unwrap();
        assert_eq!(retry_resp.status(), StatusCode::OK);
        assert_eq!(read_json(retry_resp).await["data"]["woke"], json!(true));
        assert_eq!(wake_port.wakes.lock().unwrap().len(), 1);
        assert!(wake_port.wakes.lock().unwrap()[0]
            .4
            .contains("asgn-merge-1"));

        // 7. Act: archive_failed_worker clears asgn-empty-2 from operations.workerFailures.
        let arch_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "archive_failed_worker",
                "assignmentId": "asgn-empty-2",
                "projectPath": proj
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-arch",
        )
        .await
        .unwrap();
        assert_eq!(arch_resp.status(), StatusCode::OK);
        assert_eq!(
            read_json(arch_resp).await["data"]["reviewStatus"],
            json!("dismissed")
        );

        // 8. Act: revive_lead wakes coordinator via fallback when board has no revivable row.
        let rev_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "revive_lead",
                "projectPath": proj,
                "conversationId": "coord-proj",
                "reason": "manual_ops_revive"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-act-rev",
        )
        .await
        .unwrap();
        assert_eq!(rev_resp.status(), StatusCode::OK);
        assert_eq!(read_json(rev_resp).await["data"]["woke"], json!(true));
        assert_eq!(wake_port.wakes.lock().unwrap().len(), 2);

        // Re-read GET /api/v4/attention: archived failure is gone (only 1 failure left).
        let re_read = handle(
            &routes,
            &Method::GET,
            ATTENTION_PATH,
            &HeaderMap::new(),
            b"",
            None,
            Some(&auth),
            "req-ops-reread",
        )
        .await
        .unwrap();
        let re_ops = &read_json(re_read).await["data"]["operations"];
        assert_eq!(re_ops["workerFailures"].as_array().unwrap().len(), 1);
        assert_eq!(
            re_ops["workerFailures"][0]["assignmentId"],
            json!("asgn-merge-1")
        );
    }

    #[tokio::test]
    async fn attention_act_sync_integration_branch_reports_conflict_then_syncs_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git run");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        std::fs::write(repo.join("notes.txt"), "base\n").unwrap();
        git(&["add", "notes.txt"]);
        git(&["commit", "-m", "initial"]);

        // Create an integration branch ahead of main by 1 commit.
        git(&["checkout", "-b", "tofu/integration/lane-1"]);
        std::fs::write(repo.join("notes.txt"), "from integration\n").unwrap();
        git(&["add", "notes.txt"]);
        git(&["commit", "-m", "integration commit"]);
        git(&["checkout", "main"]);

        let repo_str = normalize_project_path(repo.to_str().unwrap());
        let store = Arc::new(MockAttentionStore::new());
        let owner = 1i64;
        store.put_conv("coord-git", "Git Project", Some(&repo_str));
        store.put_record(
            "project.coordination.binding.v1",
            &format!("{owner}:{}", sha256_hex(repo_str.as_bytes())),
            json!({ "user_id": owner, "projectPath": repo_str, "conversationId": "coord-git" }),
            1,
        );
        let routes = NativeRoutes::with_store(store);
        let auth = test_auth(owner, &["conversations"]);
        let mut json_hdrs = HeaderMap::new();
        json_hdrs.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        // Unauthorized / unbound project path -> 403 Forbidden.
        let unb = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "sync_integration_branch",
                "projectPath": "/unbound/secret/repo"
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-sync-unb",
        )
        .await
        .unwrap();
        assert_eq!(unb.status(), StatusCode::FORBIDDEN);

        // Introduce overlapping dirty local edit on notes.txt -> structured CheckoutConflict!
        std::fs::write(repo.join("notes.txt"), "dirty local edit\n").unwrap();
        let conflict_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "sync_integration_branch",
                "projectPath": repo_str
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-sync-conflict",
        )
        .await
        .unwrap();
        assert_eq!(conflict_resp.status(), StatusCode::OK);
        let conflict_data = &read_json(conflict_resp).await["data"];
        assert_eq!(conflict_data["ok"], json!(false));
        assert_eq!(conflict_data["code"], json!("CheckoutConflict"));
        assert!(conflict_data["overlappingPaths"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "notes.txt"));

        // Clean local edit and sync cleanly.
        git(&["checkout", "--", "notes.txt"]);
        let ok_resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "sync_integration_branch",
                "projectPath": repo_str
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-sync-ok",
        )
        .await
        .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_data = &read_json(ok_resp).await["data"];
        assert_eq!(ok_data["ok"], json!(true));
        assert_eq!(ok_data["synced"], json!(true));
        assert_eq!(ok_data["remainingAhead"], json!(0));
        assert_eq!(
            std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "from integration\n"
        );
    }

    #[tokio::test]
    async fn attention_act_bulk_archive_failed_workers_is_project_scoped_and_skips_live_workers() {
        let store = Arc::new(MockAttentionStore::new());
        let owner = 1i64;
        let other_owner = 2i64;
        let proj_a = "/workspace/proj-a";
        let proj_b = "/workspace/proj-b";

        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-a1"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-a1",
                "worker_conversation_id": "worker-a1",
                "parent_conversation_id": "coord-a",
                "project_path": proj_a,
                "title": "Failed worker 1",
                "status": "failed",
                "error": "timeout"
            }),
            1,
        );
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-a2"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-a2",
                "worker_conversation_id": "worker-a2",
                "parent_conversation_id": "coord-a",
                "project_path": proj_a,
                "title": "Stalled worker 2",
                "status": "stalled",
                "error": "stalled"
            }),
            1,
        );
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-a-live"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-a-live",
                "worker_conversation_id": "worker-a-live",
                "parent_conversation_id": "coord-a",
                "project_path": proj_a,
                "title": "Currently running worker",
                "status": "running"
            }),
            1,
        );
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:asgn-b1"),
            json!({
                "owner": owner,
                "assignment_id": "asgn-b1",
                "worker_conversation_id": "worker-b1",
                "parent_conversation_id": "coord-b",
                "project_path": proj_b,
                "title": "Other project failed worker",
                "status": "failed"
            }),
            1,
        );
        store.put_record(
            router::WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{other_owner}:asgn-other-owner"),
            json!({
                "owner": other_owner,
                "assignment_id": "asgn-other-owner",
                "worker_conversation_id": "worker-other",
                "parent_conversation_id": "coord-other",
                "project_path": proj_a,
                "title": "Foreign owner failure",
                "status": "failed"
            }),
            1,
        );
        store.active_jobs.lock().unwrap().push(json!({
            "user_id": owner,
            "conversation_id": "worker-a-live",
            "assignment_id": "asgn-a-live",
            "status": "running"
        }));

        let routes = NativeRoutes::with_store(store.clone());
        let auth = test_auth(owner, &["conversations", "chat"]);
        let mut json_hdrs = HeaderMap::new();
        json_hdrs.insert("content-type", HeaderValue::from_static("application/json"));

        // Reject missing filter.
        let bad = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({ "action": "bulk_archive_failed_workers" })).unwrap(),
            None,
            Some(&auth),
            "req-bulk-bad",
        )
        .await
        .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Bulk archive proj_a failures: archives asgn-a1 and asgn-a2, skips live worker, leaves proj_b & other_owner untouched.
        let resp = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "bulk_archive_failed_workers",
                "projectPath": proj_a
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-bulk-ok",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let data = &read_json(resp).await["data"];
        assert_eq!(data["ok"], json!(true));
        assert_eq!(data["archivedCount"], json!(2));
        assert_eq!(data["skippedLiveCount"], json!(1));

        // Second call is idempotent (0 newly archived, 2 already archived).
        let resp2 = handle(
            &routes,
            &Method::POST,
            ATTENTION_ACT_PATH,
            &json_hdrs,
            &serde_json::to_vec(&json!({
                "action": "bulk_archive_failed_workers",
                "projectPath": proj_a
            }))
            .unwrap(),
            None,
            Some(&auth),
            "req-bulk-idempotent",
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let data2 = &read_json(resp2).await["data"];
        assert_eq!(data2["archivedCount"], json!(0));
        assert_eq!(data2["alreadyArchivedCount"], json!(2));

        // proj_b and other_owner failures remain unarchived.
        let b_rec = store
            .records
            .lock()
            .unwrap()
            .get(&(
                router::WORKER_ASSIGNMENT_NAMESPACE.to_owned(),
                format!("{owner}:asgn-b1"),
            ))
            .cloned()
            .unwrap()
            .0;
        assert!(b_rec.get("archivedByOwnerAt").is_none());
        let other_rec = store
            .records
            .lock()
            .unwrap()
            .get(&(
                router::WORKER_ASSIGNMENT_NAMESPACE.to_owned(),
                format!("{other_owner}:asgn-other-owner"),
            ))
            .cloned()
            .unwrap()
            .0;
        assert!(other_rec.get("archivedByOwnerAt").is_none());
    }
}
