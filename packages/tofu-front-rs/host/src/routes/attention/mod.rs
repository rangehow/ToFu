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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, peer_ip, principal, request_id,
    ))
}

async fn handle_inner(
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
            read::handle_attention_read(routes, method, path, headers, principal, request_id).await,
        );
    }
    if path == ATTENTION_ACT_PATH && *method == Method::POST {
        return Some(
            actions::handle_attention_act(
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

mod actions;

mod read;

#[cfg(test)]
mod tests;
