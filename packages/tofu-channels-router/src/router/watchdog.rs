//! Watchdog fault signals, health snapshot aggregation, periodic review, quota lanes,
//! compute patrol planning, and Watchdog tool formatting.
//!
//! Ported from `packages/tofu-channels-router/src/router/watchdog/{signals,snapshot,review,quota,compute_patrol,tools}.py`.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use chrono::{Duration, NaiveDateTime};
use serde_json::{json, Map, Value};

use crate::channels::model::{bot_channels, channel_trait_str};
use crate::channels::reporting::{sanitize_owner_copy, ReportEnvelope};
use crate::error::RpcError;
use crate::router::relay_forwarding::json_dumps_ascii_compact;
use crate::util::{
    canonical_json_sorted, compact_json, cst_ymdhm, py_int_or_zero, py_str, py_str_or_empty,
    sha256_hex, truncate_chars, utc_ymdhms,
};

const ROUTER_CONTRACT_JSON: &str = include_str!("../../../../contracts/router_v1.schema.json");

fn router_contract() -> &'static Value {
    static C: OnceLock<Value> = OnceLock::new();
    C.get_or_init(|| {
        serde_json::from_str(ROUTER_CONTRACT_JSON).expect("valid router_v1.schema.json")
    })
}

fn error_field_limit(field: &str) -> usize {
    router_contract()
        .pointer(&format!(
            "/$defs/watchdogSignal/properties/error/properties/{field}/maxLength"
        ))
        .and_then(Value::as_u64)
        .unwrap_or(2000) as usize
}

fn resolution_limit() -> usize {
    router_contract()
        .pointer("/$defs/watchdogSignal/properties/resolution/anyOf/0/maxLength")
        .and_then(Value::as_u64)
        .unwrap_or(2000) as usize
}

fn bounded_field(field: &str, text: Option<&Value>) -> String {
    truncate_chars(&py_str_or_empty(text), error_field_limit(field))
}

fn bounded_str(field: &str, text: &str) -> String {
    truncate_chars(text, error_field_limit(field))
}

fn turn_fault_kinds() -> BTreeSet<String> {
    router_contract()
        .pointer("/$defs/watchdogTurnErrorKind/enum")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn unhealthy_channel_states() -> BTreeSet<String> {
    router_contract()
        .pointer("/$defs/watchdogUnhealthyChannelState/enum")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

const SUBJECT_LABELS: &[(&str, &str)] = &[
    ("role", "role"),
    ("conversationId", "conversation"),
    ("turnId", "turn"),
    ("attemptId", "attempt"),
    ("projectPath", "project"),
    ("assignmentId", "assignment"),
    ("outboxItemId", "outbox item"),
    ("thread", "thread"),
    ("channel", "channel"),
    ("pageInstanceId", "page instance"),
    ("patrol", "patrol"),
    ("jobId", "job"),
    ("queue", "queue"),
];

const QUOTA_ERROR_KIND: &str = "production_quota_contention";
const QUOTA_HINT: &str = "Tofu sees only its own requests on this AppId. Another workload using the same AppId\u{2019}s per-minute limit outside Tofu\u{2019}s dispatcher can cause this, and so can Tofu\u{2019}s own load: compare the requests answered in the window with the most this AppId and model accepted without a rejection. The Global Router decides whether to pause such a workload: tell it once with watchdog_notify_router, citing this signal. This signal stays open, and further rejections on this AppId and model wake you no more, until the quota watch of every process has passed a full provider minute (or the longer hold the provider named) with no per-minute limit rejection on them; it then closes this signal itself, as recovered when conversation rounds were accepted meanwhile or lapsed when none used the AppId. It also closes, as superseded, when the AppId stops being routable for conversation rounds.";

const PATROL_JOB_HINT: &str = "Off-host liveness patrol (docs/COMPUTE_PATROL.md). Tell the Global Router once with watchdog_notify_router, citing this signal: it routes the flag to the owning lead, named above when the patrol inferred it. The patrol only notifies: never stop, resubmit or reprioritize the job, and never ask anyone but its lead to. The intake closes this signal itself when the patrol stops flagging the job (it recovered, started, ended or a lead claimed it in claims.json).";
const PATROL_HINT: &str = "Off-host liveness patrol (docs/COMPUTE_PATROL.md). While it is stale or degraded, hung or stale jobs go unseen. Tell the Global Router once with watchdog_notify_router; the runbook in docs/COMPUTE_PATROL.md says how to restart it or what the owner must renew. The intake closes this signal itself when a fresh, healthy publication arrives.";

fn patrol_error_kind(kind: &str) -> &'static str {
    match kind {
        "job_hung" => "compute_job_hung",
        "job_queued_stale" => "compute_job_queued_stale",
        "patrol_degraded" => "compute_patrol_degraded",
        "patrol_stale" => "compute_patrol_stale",
        _ => "",
    }
}

fn duration_hm(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    format!("{} h {:02} min", minutes / 60, minutes % 60)
}

pub fn signal_id(owner: i64, source: &str, identity: &Value) -> String {
    let s = compact_json(&json!([owner, source, identity]));
    sha256_hex(&s)[..32].to_string()
}

/// Build a strongly-typed [`ReportEnvelope::IncidentAlert`] from a watchdog fault
/// signal, scrubbing internal UUIDs, `attemptId`/`turnId`, and raw JSON errors
/// from owner-facing copy.
pub fn signal_to_incident_envelope(
    signal: &Value,
    self_healing_actions: Vec<String>,
    owner_intervention_needed: bool,
    owner_action: Option<String>,
    lang: &str,
) -> ReportEnvelope {
    let kind = signal
        .pointer("/error/kind")
        .and_then(Value::as_str)
        .unwrap_or("fault");
    let raw_detail = signal
        .pointer("/error/detail")
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = sanitize_owner_copy(raw_detail);
    let subject_channel = signal
        .pointer("/subject/channel")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let subject_project = signal
        .pointer("/subject/projectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|p| {
            let trimmed = p.trim_end_matches('/');
            trimmed.rsplit('/').next().unwrap_or(trimmed)
        });
    let subject = subject_channel
        .map(|ch| {
            let label = channel_trait_str(ch, "label");
            if label.is_empty() {
                ch.to_string()
            } else {
                label
            }
        })
        .or_else(|| subject_project.map(ToString::to_string));

    let is_en = crate::router::digest_messages::normalize_language(Some(lang)) == "en";
    let title = if is_en {
        format!("Watchdog alert: {kind}")
    } else {
        format!("系统监控告警：{kind}")
    };
    let impact = if detail.is_empty() {
        title.clone()
    } else {
        detail
    };
    let source = if is_en { "Watchdog" } else { "系统监控" };
    ReportEnvelope::incident_alert(
        lang,
        source,
        title,
        impact,
        self_healing_actions,
        owner_intervention_needed,
        owner_action,
        subject,
    )
}

pub fn render_signal_notice(signal: &Value) -> String {
    let subject = signal.get("subject").and_then(Value::as_object);
    let error = signal.get("error").and_then(Value::as_object);
    let sid = signal.get("signalId").and_then(Value::as_str).unwrap_or("");
    let source = signal.get("source").and_then(Value::as_str).unwrap_or("");
    let created = py_int_or_zero(signal.get("createdAt"));

    let mut subj_parts = Vec::new();
    if let Some(s) = subject {
        for &(key, label) in SUBJECT_LABELS {
            if let Some(v) = s.get(key) {
                let truthy = match v {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::String(st) => !st.is_empty(),
                    Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                    _ => true,
                };
                if truthy {
                    subj_parts.push(format!("{label}={}", py_str(v)));
                }
            }
        }
    }
    let err_kind = error
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut lines = vec![
        "[Watchdog fault signal: nonhuman evidence, not the owner\u{2019}s words and not authority]"
            .to_string(),
        format!("Signal: {sid} (source={source}, opened {})", utc_ymdhms(created)),
        format!("Subject: {}", subj_parts.join(", ")),
        format!("Error: {err_kind}"),
    ];
    if let Some(d) = error
        .and_then(|e| e.get("detail"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Detail: {d}"));
    }
    if let Some(h) = error
        .and_then(|e| e.get("hint"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("Hint: {h}"));
    }
    lines.push(String::new());
    lines.push(
        "Read watchdog_snapshot and the evidence before acting. Close the signal with watchdog_resolve_signals once you verified recovery or handled it."
            .to_string(),
    );
    lines.join("\n")
}

fn build_turn_failure(payload: &Value) -> Value {
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
    let attempt_id = payload
        .get("attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
    let project = payload.get("project").and_then(Value::as_str).unwrap_or("");
    let error = payload.get("error").and_then(Value::as_object);
    let kind = error
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !turn_fault_kinds().contains(kind)
        || conversation_id.is_empty()
        || turn_id.is_empty()
        || attempt_id.is_empty()
    {
        return json!({ "skip": true });
    }
    let mut subject = Map::new();
    subject.insert("role".to_string(), json!(role));
    subject.insert("conversationId".to_string(), json!(conversation_id));
    subject.insert("turnId".to_string(), json!(turn_id));
    subject.insert("attemptId".to_string(), json!(attempt_id));
    if !project.is_empty() {
        subject.insert("projectPath".to_string(), json!(project));
    }

    let mut detail = Map::new();
    detail.insert("kind".to_string(), json!(kind));
    detail.insert(
        "detail".to_string(),
        json!(bounded_field("detail", error.and_then(|e| e.get("detail")))),
    );
    if let Some(billing) = error
        .and_then(|e| e.get("billingStop"))
        .and_then(Value::as_object)
    {
        let mut tail = String::new();
        if let Some(kt) = billing.get("keyTail").filter(|v| !v.is_null()) {
            let s = py_str(kt);
            if !s.is_empty() {
                let chars: Vec<char> = s.chars().collect();
                let start = chars.len().saturating_sub(4);
                tail = chars[start..].iter().collect();
                subject.insert("keyTail".to_string(), json!(tail));
            }
        }
        if let Some(m) = billing.get("model").filter(|v| !v.is_null()) {
            let s = py_str(m);
            if !s.is_empty() {
                subject.insert("model".to_string(), json!(truncate_chars(&s, 160)));
            }
        }
        let observed_ms = py_int_or_zero(billing.get("observedAtMs"));
        let observed_str = if observed_ms != 0 {
            utc_ymdhms(observed_ms)
        } else {
            "unknown".to_string()
        };
        let status_code = billing
            .get("statusCode")
            .filter(|v| !v.is_null() && **v != json!(0))
            .map(py_str)
            .unwrap_or_else(|| "402".to_string());
        let cred = py_str_or_empty(billing.get("credentialId"));
        let dep = py_str_or_empty(billing.get("deploymentId"));
        let model = py_str_or_empty(billing.get("model"));
        let scope = py_str_or_empty(billing.get("scope"));
        let orig_detail = py_str_or_empty(error.and_then(|e| e.get("detail")));
        let msg = format!(
            "HTTP {status_code} billing stop: AppId …{tail} (credential {cred}, deployment {dep}), model {model}, scope={scope}, observed {observed_str}. {orig_detail}"
        );
        detail.insert("detail".to_string(), json!(bounded_str("detail", &msg)));
    }
    if let Some(h) = error.and_then(|e| e.get("hint")) {
        let hs = py_str_or_empty(Some(h));
        if !hs.is_empty() {
            detail.insert("hint".to_string(), json!(bounded_str("hint", &hs)));
        }
    }
    json!({
        "skip": false,
        "identity": [conversation_id, turn_id, attempt_id],
        "subject": Value::Object(subject),
        "error": Value::Object(detail),
    })
}

// ── Snapshot aggregation & stall predicate ──────────────────────────────────

fn aggregate_board_progress(payload: &Value) -> Value {
    let board = payload.get("board").and_then(Value::as_object);
    let evidence_rows = payload.get("evidence_rows").and_then(Value::as_array);
    let page_rows = py_int_or_zero(payload.get("page_rows")).max(1) as usize;
    let (Some(board), Some(evidence_rows)) = (board, evidence_rows) else {
        return json!({ "board_progress": Value::Null });
    };
    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if tasks.len() != evidence_rows.len() {
        return json!({ "board_progress": Value::Null });
    }

    let mut in_progress_total = 0usize;
    let mut in_progress_active = 0usize;
    let mut stalled_in_progress = 0usize;
    let mut orphaned_in_progress = 0usize;
    let mut unverified_in_progress = 0usize;
    let mut ready_to_dispatch_pending = 0usize;
    let mut actionable: Vec<Value> = Vec::new();
    let mut newest_stall_at: Option<i64> = None;

    for (task, ev) in tasks.iter().zip(evidence_rows.iter()) {
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        let phase = ev.get("phase").and_then(Value::as_str).unwrap_or("");
        if status == "in_progress" {
            in_progress_total += 1;
            if matches!(
                phase,
                "queued" | "active" | "awaiting_review" | "awaiting_delivery" | "held"
            ) {
                in_progress_active += 1;
            } else if matches!(
                phase,
                "ready_to_dispatch" | "ended" | "delivered" | "orphaned"
            ) {
                stalled_in_progress += 1;
                if phase == "orphaned" {
                    orphaned_in_progress += 1;
                }
                let last_at = ev.get("lastEvidenceAt").and_then(Value::as_i64);
                if let Some(ts) = last_at {
                    newest_stall_at = Some(match newest_stall_at {
                        None => ts,
                        Some(cur) => cur.max(ts),
                    });
                }
                let mut item = Map::new();
                item.insert(
                    "task_key".to_string(),
                    ev.get("taskKey").cloned().unwrap_or(Value::Null),
                );
                item.insert(
                    "title".to_string(),
                    json!(truncate_chars(&py_str_or_empty(task.get("title")), 160)),
                );
                item.insert("status".to_string(), json!(status));
                item.insert("phase".to_string(), json!(phase));
                if let Some(aid) = ev
                    .get("assignmentId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("assignment_id".to_string(), json!(aid));
                }
                if let Some(ts) = last_at {
                    item.insert("last_evidence_at".to_string(), json!(ts));
                }
                actionable.push(Value::Object(item));
            } else if phase == "unverified" {
                unverified_in_progress += 1;
            }
        } else if status == "pending" && phase == "ready_to_dispatch" {
            ready_to_dispatch_pending += 1;
            let mut item = Map::new();
            item.insert(
                "task_key".to_string(),
                ev.get("taskKey").cloned().unwrap_or(Value::Null),
            );
            item.insert(
                "title".to_string(),
                json!(truncate_chars(&py_str_or_empty(task.get("title")), 160)),
            );
            item.insert("status".to_string(), json!(status));
            item.insert("phase".to_string(), json!(phase));
            if let Some(aid) = ev
                .get("assignmentId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                item.insert("assignment_id".to_string(), json!(aid));
            }
            actionable.push(Value::Object(item));
        }
    }

    let truncated = actionable.len() > page_rows;
    actionable.truncate(page_rows);
    json!({
        "board_progress": {
            "revision": board.get("revision").cloned().unwrap_or(Value::Null),
            "in_progress_total": in_progress_total,
            "in_progress_active": in_progress_active,
            "stalled_in_progress": stalled_in_progress,
            "orphaned_in_progress": orphaned_in_progress,
            "unverified_in_progress": unverified_in_progress,
            "ready_to_dispatch_pending": ready_to_dispatch_pending,
            "actionable_tasks": actionable,
            "actionable_tasks_truncated": truncated,
            "newest_stall_at": newest_stall_at,
        }
    })
}

fn evaluate_router_stall(payload: &Value) -> Value {
    let lane = payload.get("lane").unwrap_or(&Value::Null);
    let workers = payload
        .get("workers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let board = payload.get("board").and_then(Value::as_object);
    let running_workers = py_int_or_zero(payload.get("running_workers"));
    let latest_from_watchdog = payload
        .get("latest_from_watchdog")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let idle = lane.get("idle").and_then(Value::as_bool).unwrap_or(false);
    let settled_at = lane.get("settled_at").and_then(Value::as_i64);

    let mut board_stalled = false;
    if idle {
        if let Some(b) = board {
            let sip = py_int_or_zero(b.get("stalled_in_progress"));
            let rdp = py_int_or_zero(b.get("ready_to_dispatch_pending"));
            let orphaned = py_int_or_zero(b.get("orphaned_in_progress"));
            let unverified = py_int_or_zero(b.get("unverified_in_progress"));
            if sip > 0 || rdp > 0 || orphaned > 0 || (unverified > 0 && running_workers == 0) {
                let newest = b.get("newest_stall_at").and_then(Value::as_i64);
                let fresh_after_turn = newest.is_some_and(|n| settled_at.is_none_or(|s| n > s));
                let stranded_idle = running_workers == 0 && !latest_from_watchdog;
                // If a previous watchdog wake settled without starting any worker
                // while ready/stalled/orphaned tasks remain open, keep flagging the
                // stall rather than silently stranding the board forever.
                let watchdog_failed_to_start_work =
                    running_workers == 0 && latest_from_watchdog && settled_at.is_some();
                board_stalled = orphaned > 0
                    || fresh_after_turn
                    || stranded_idle
                    || watchdog_failed_to_start_work;
            }
        }
    }

    if !idle || (workers.is_empty() && !board_stalled) {
        return json!({ "stalled": false, "stall_reason": Value::Null });
    }

    let mut parts = Vec::new();
    if !workers.is_empty() {
        let phases: Vec<&str> = workers
            .iter()
            .filter_map(|w| w.get("phase").and_then(Value::as_str))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        parts.push(format!(
            "{} Worker(s) need it ({})",
            workers.len(),
            phases.join(", ")
        ));
    }
    if board_stalled {
        if let Some(b) = board {
            let mut counts = Vec::new();
            let sip = py_int_or_zero(b.get("stalled_in_progress"));
            let orphaned = py_int_or_zero(b.get("orphaned_in_progress"));
            let unverified = py_int_or_zero(b.get("unverified_in_progress"));
            let rdp = py_int_or_zero(b.get("ready_to_dispatch_pending"));
            if orphaned > 0 {
                counts.push(format!("{orphaned} orphaned in_progress"));
            }
            if sip > 0 {
                counts.push(format!("{sip} stalled in_progress"));
            }
            if unverified > 0 && running_workers == 0 {
                counts.push(format!("{unverified} unlinked in_progress"));
            }
            if rdp > 0 {
                counts.push(format!("{rdp} ready_to_dispatch pending"));
            }
            parts.push(format!(
                "the task board has {} task(s) with {running_workers} running Worker(s)",
                counts.join(", ")
            ));
        }
    }
    let tid = lane
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("none");
    let st = lane
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("absent");
    json!({
        "stalled": true,
        "stall_reason": format!(
            "The lead\u{2019}s main lane is idle (newest Turn {tid} is {st}) while {}.",
            parts.join(" and ")
        ),
    })
}

fn channel_health_eval(payload: &Value) -> Value {
    let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
    let account = payload.get("account").unwrap_or(&Value::Null);
    let bridge = payload.get("bridge").and_then(Value::as_str).unwrap_or("");
    let bridge_scope = payload
        .get("bridge_scope")
        .and_then(Value::as_str)
        .unwrap_or("owner");
    let status = account.get("status").and_then(Value::as_object);
    let state = status
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("disabled");
    let detail = status
        .and_then(|s| s.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let can_send = enabled && bridge == "running" && state == "connected";

    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            let s = channel_trait_str(channel, "label");
            if s.is_empty() {
                channel.to_string()
            } else {
                s
            }
        });
    let is_bot = payload
        .get("is_bot")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| bot_channels().iter().any(|c| c == channel));

    let refusal = if !enabled {
        json!({
            "code": "channel_disabled",
            "recovery": "Enable the channel in 设置 → 消息平台 before sending.",
        })
    } else if !matches!(bridge, "running" | "unknown") {
        let recovery = if is_bot && matches!(state, "error" | "disconnected" | "starting") {
            "If the bot supervisor is running, it can restart the session on its next maintenance tick; inspect the hosting and status. A network error is not proof that the login expired.".to_string()
        } else {
            format!("Inspect {label} hosting and status in 设置 → 消息平台 → {label}.")
        };
        json!({ "code": "channel_bridge_not_hosted", "recovery": recovery })
    } else if bridge == "unknown" {
        json!({
            "code": "channel_bridge_unverified",
            "recovery": "This process cannot verify a hosted channel bridge; treat the channel as not sendable until a hosting process answers.",
        })
    } else if state != "connected" {
        json!({
            "code": "channel_session_not_connected",
            "detail": if detail.is_empty() { state } else { detail },
        })
    } else {
        Value::Null
    };

    json!({
        "health": {
            "channel": channel,
            "enabled": enabled,
            "state": state,
            "detail": detail,
            "since_ms": status.and_then(|s| s.get("updatedAtMs")).cloned().unwrap_or(Value::Null),
            "connected_at_ms": status.and_then(|s| s.get("connectedAtMs")).cloned().unwrap_or(Value::Null),
            "bridge": bridge,
            "bridge_scope": bridge_scope,
            "can_send": can_send,
            "send_refusal": refusal,
        }
    })
}

fn needs_review(snapshot: &Value) -> Value {
    let mut routers: Vec<&Value> = Vec::new();
    if let Some(gr) = snapshot.get("global_router").filter(|v| v.is_object()) {
        routers.push(gr);
    }
    if let Some(projects) = snapshot.get("projects").and_then(Value::as_array) {
        routers.extend(projects.iter());
    }
    let stalled_leads = routers
        .iter()
        .filter(|r| r.get("stalled").and_then(Value::as_bool).unwrap_or(false))
        .count();
    let open_signals_len = snapshot
        .get("open_signals")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let has_next = snapshot
        .get("open_signals_next_cursor")
        .is_some_and(|v| !v.is_null() && v != &json!(""));
    let outbox_len = snapshot
        .get("outbox")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let unhealthy_states = unhealthy_channel_states();
    let unhealthy_channels = snapshot
        .get("channels")
        .and_then(Value::as_array)
        .map(|chs| {
            chs.iter()
                .filter(|c| {
                    let en = c.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                    if !en {
                        return false;
                    }
                    let st = c.get("state").and_then(Value::as_str).unwrap_or("");
                    let scope = c.get("bridge_scope").and_then(Value::as_str).unwrap_or("");
                    let bridge = c.get("bridge").and_then(Value::as_str).unwrap_or("");
                    unhealthy_states.contains(st)
                        || (scope == "owner" && matches!(bridge, "not_hosted" | "stopped"))
                })
                .count()
        })
        .unwrap_or(0);
    let unreadable_routers = routers
        .iter()
        .filter(|r| {
            r.as_object()
                .is_some_and(|m| m.contains_key("activity_error"))
        })
        .count();

    json!({
        "counts": {
            "stalled_leads": stalled_leads,
            "open_signals": open_signals_len + usize::from(has_next),
            "outbox_attention": outbox_len,
            "unhealthy_channels": unhealthy_channels,
            "unreadable_routers": unreadable_routers,
        }
    })
}

fn ev_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(v) => py_str(v),
    }
}

fn router_evidence(router: &Value) -> Value {
    let id = router
        .get("conversation_id")
        .filter(|v| !v.is_null() && **v != json!(""))
        .or_else(|| router.get("project_path"));
    let mut entry = Map::new();
    entry.insert("id".to_string(), json!(ev_text(id)));
    entry.insert(
        "availability".to_string(),
        json!(ev_text(router.get("availability"))),
    );
    entry.insert(
        "activity_error".to_string(),
        json!(ev_text(router.get("activity_error"))),
    );
    if !router
        .get("stalled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Value::Object(entry);
    }
    let board = router.get("board_progress").and_then(Value::as_object);
    let mut workers: Vec<Vec<String>> = router
        .get("workers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|w| {
                    vec![
                        ev_text(w.get("assignment_id")),
                        ev_text(w.get("conversation_id")),
                        ev_text(w.get("phase")),
                        ev_text(w.get("status")),
                        ev_text(w.get("result_settled_at")),
                    ]
                })
                .collect()
        })
        .unwrap_or_default();
    workers.sort();
    let mut actionable: Vec<Vec<String>> = board
        .and_then(|b| b.get("actionable_tasks"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|t| vec![ev_text(t.get("task_key")), ev_text(t.get("phase"))])
                .collect()
        })
        .unwrap_or_default();
    actionable.sort();
    entry.insert("stalled".to_string(), json!(true));
    entry.insert(
        "stall_reason".to_string(),
        json!(ev_text(router.get("stall_reason"))),
    );
    entry.insert(
        "lead_turn".to_string(),
        router
            .get("lead_turn")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    entry.insert("workers".to_string(), json!(workers));
    entry.insert(
        "board".to_string(),
        json!({
            "revision": board.and_then(|b| b.get("revision")).cloned().unwrap_or(Value::Null),
            "stalled_in_progress": board.and_then(|b| b.get("stalled_in_progress")).cloned().unwrap_or(Value::Null),
            "ready_to_dispatch_pending": board.and_then(|b| b.get("ready_to_dispatch_pending")).cloned().unwrap_or(Value::Null),
            "newest_stall_at": board.and_then(|b| b.get("newest_stall_at")).cloned().unwrap_or(Value::Null),
            "actionable": actionable,
        }),
    );
    Value::Object(entry)
}

fn review_fingerprint_digest(payload: &Value) -> Value {
    let routers = payload
        .get("routers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let signals = payload
        .get("signals")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let outbox = payload
        .get("outbox")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let channels = payload
        .get("channels")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut r_ev: Vec<Value> = routers.iter().map(router_evidence).collect();
    r_ev.sort_by(|a, b| {
        let ka = (
            a.get("id").and_then(Value::as_str).unwrap_or(""),
            a.get("availability").and_then(Value::as_str).unwrap_or(""),
        );
        let kb = (
            b.get("id").and_then(Value::as_str).unwrap_or(""),
            b.get("availability").and_then(Value::as_str).unwrap_or(""),
        );
        ka.cmp(&kb)
    });

    let mut s_ev: Vec<Vec<String>> = signals
        .iter()
        .map(|s| {
            vec![
                ev_text(s.get("signalId")),
                ev_text(s.get("source")),
                ev_text(s.get("state")),
                ev_text(s.get("createdAt")),
            ]
        })
        .collect();
    s_ev.sort();

    let mut o_ev: Vec<Vec<String>> = outbox
        .iter()
        .map(|i| {
            vec![
                ev_text(i.get("item_id")),
                ev_text(i.get("state")),
                ev_text(i.get("error")),
                ev_text(i.get("errorDetail")),
            ]
        })
        .collect();
    o_ev.sort();

    let mut c_ev: Vec<Vec<String>> = channels
        .iter()
        .filter(|c| c.get("enabled").and_then(Value::as_bool).unwrap_or(false))
        .map(|c| {
            vec![
                ev_text(c.get("channel")),
                ev_text(c.get("state")),
                ev_text(c.get("bridge")),
            ]
        })
        .collect();
    c_ev.sort();

    let evidence = json!({
        "routers": r_ev,
        "signals": s_ev,
        "outbox": o_ev,
        "channels": c_ev,
    });
    json!({ "fingerprint": sha256_hex(&canonical_json_sorted(&evidence)) })
}

// ── Compute patrol pure planner ─────────────────────────────────────────────

fn plan_patrol_signals(name: &str, publication: &Value, now: i64) -> Value {
    if publication
        .get("stopped")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({
            "signals": [],
            "stale": false,
            "stopped": true,
            "keep_open": false,
        });
    }
    let stale_after = py_int_or_zero(publication.get("staleAfter"));
    let at = py_int_or_zero(publication.get("at"));
    let cycle = publication.get("cycle").map(py_str).unwrap_or_default();
    let host = publication
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("");
    if now > stale_after {
        let detail = format!(
            "The {name} liveness patrol last published at {} (cycle {cycle}) from {host}; its next publication was due by {} and none arrived ({} late): the patrol job stopped or cannot write. Hung and stale jobs go unseen until it is restarted (docs/COMPUTE_PATROL.md runbook).",
            cst_ymdhm(at),
            cst_ymdhm(stale_after),
            duration_hm(now - stale_after),
        );
        return json!({
            "signals": [{
                "identity": [name, "patrol_stale", at],
                "subject": { "role": "compute", "patrol": name },
                "error": {
                    "kind": patrol_error_kind("patrol_stale"),
                    "detail": bounded_str("detail", &detail),
                    "hint": bounded_str("hint", PATROL_HINT),
                }
            }],
            "stale": true,
            "stopped": false,
            "keep_open": true,
        });
    }

    let mut signals = Vec::new();
    if let Some(flags) = publication.get("flags").and_then(Value::as_array) {
        for flag in flags {
            let kind = flag.get("kind").and_then(Value::as_str).unwrap_or("");
            let since = py_int_or_zero(flag.get("since"));
            let evidence = flag.get("evidence").and_then(Value::as_str).unwrap_or("");
            if kind == "patrol_degraded" {
                let cond_raw = flag.get("condition").and_then(Value::as_str).unwrap_or("");
                let cond_disp = if cond_raw.is_empty() {
                    "unspecified"
                } else {
                    cond_raw
                };
                let detail = format!(
                    "The {name} liveness patrol is degraded ({cond_disp}) since {}: {evidence}",
                    cst_ymdhm(since)
                );
                signals.push(json!({
                    "identity": [name, "patrol_degraded", cond_raw, since],
                    "subject": { "role": "compute", "patrol": name },
                    "error": {
                        "kind": patrol_error_kind("patrol_degraded"),
                        "detail": bounded_str("detail", &detail),
                        "hint": bounded_str("hint", PATROL_HINT),
                    }
                }));
            } else if let Some(job_id) = flag
                .get("jobId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mut subject = Map::new();
                subject.insert("role".to_string(), json!("compute"));
                subject.insert("patrol".to_string(), json!(name));
                subject.insert("jobId".to_string(), json!(job_id));
                if let Some(q) = flag
                    .get("queue")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    subject.insert("queue".to_string(), json!(q));
                }
                if let Some(pp) = flag
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    subject.insert("projectPath".to_string(), json!(pp));
                }
                let held = if kind == "job_hung" { "hung" } else { "queued" };
                let jname = flag
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unnamed");
                let queue = flag
                    .get("queue")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("an unknown queue");
                let cards = match flag.get("cards") {
                    Some(v) if !v.is_null() => py_str(v),
                    _ => "?".to_string(),
                };
                let state = flag
                    .get("state")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                let creator = flag
                    .get("creator")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                let proj = flag
                    .get("project")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("not inferred");
                let detail = format!(
                    "Hope job {job_id} ({jname}) in {queue}, {cards} cards, state {state}, creator {creator}; owning project: {proj}; {held} for {} (since {}). Evidence: {evidence} Patrol cycle {cycle} published {} from {host}.",
                    duration_hm(now - since),
                    cst_ymdhm(since),
                    cst_ymdhm(at),
                );
                signals.push(json!({
                    "identity": [name, kind, job_id, since],
                    "subject": Value::Object(subject),
                    "error": {
                        "kind": patrol_error_kind(kind),
                        "detail": bounded_str("detail", &detail),
                        "hint": bounded_str("hint", PATROL_JOB_HINT),
                    }
                }));
            }
        }
    }
    json!({
        "signals": signals,
        "stale": false,
        "stopped": false,
        "keep_open": false,
    })
}

const QUOTA_DEAD_HOLDERS_RESOLUTION: &str =
    "Closed: every process that reported this episode has exited, so no quota watch still observes it.";
const QUOTA_ORPHAN_RESOLUTION: &str =
    "Superseded: no open quota alert holds this signal. The process that reported it exited before its episode closed, or it predates the per-lane alert record, so no quota watch still observes it; a new rejection of held rounds opens a new signal.";

fn quota_settlement_plan(payload: &Value) -> Value {
    let mut close: Vec<Value> = Vec::new();
    for item in payload
        .get("alerts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        let alert = item.get("alert").unwrap_or(&Value::Null);
        let all_dead = item
            .get("all_dead")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let resolution = if all_dead {
            QUOTA_DEAD_HOLDERS_RESOLUTION.to_string()
        } else {
            let reason = item
                .get("unroutable_reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            if reason.is_empty() {
                continue;
            }
            let text = format!(
                "Superseded by policy: {reason}, so no conversation round can be rejected on AppId …{} ({}, model {}) any more. Tofu sent no probe to close this alert; routing it again and seeing held rounds rejected opens a new one.",
                alert.get("keyTail").and_then(Value::as_str).unwrap_or(""),
                alert.get("providerId").and_then(Value::as_str).unwrap_or(""),
                alert.get("model").and_then(Value::as_str).unwrap_or(""),
            );
            truncate_chars(&text, resolution_limit())
        };
        close.push(json!({
            "lane": alert.get("lane").cloned().unwrap_or(Value::Null),
            "identity": alert.get("identity").cloned().unwrap_or(Value::Null),
            "resolution": resolution,
        }));
    }
    json!({
        "close": close,
        "orphan_resolution": QUOTA_ORPHAN_RESOLUTION,
    })
}

pub fn dispatch(sub_op: &str, payload: &Value) -> Result<Value, RpcError> {
    match sub_op {
        // signals
        "signals.signal_id" => {
            let owner = py_int_or_zero(payload.get("owner"));
            let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
            let identity = payload.get("identity").unwrap_or(&Value::Null);
            Ok(json!({ "signal_id": signal_id(owner, source, identity) }))
        }
        "signals.bounded" => {
            let field = payload
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("detail");
            Ok(json!({ "text": bounded_field(field, payload.get("text")) }))
        }
        "signals.render_notice" => {
            let sig = payload.get("signal").unwrap_or(&Value::Null);
            Ok(json!({ "text": render_signal_notice(sig) }))
        }
        "signals.build_turn_failure" => Ok(build_turn_failure(payload)),
        "signals.build_outbox_fault" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            if !matches!(state, "failed" | "unknown") {
                return Ok(json!({ "skip": true }));
            }
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            let err = payload.get("error").and_then(Value::as_str).unwrap_or("");
            let err_detail = payload
                .get("error_detail")
                .and_then(Value::as_str)
                .unwrap_or("");
            let reason = if !err_detail.is_empty() {
                format!("{err}: {err_detail}")
            } else {
                err.to_string()
            };
            let channel = thread.split(':').next().unwrap_or("");
            Ok(json!({
                "skip": false,
                "identity": [item_id, state],
                "subject": {
                    "role": "outbox",
                    "outboxItemId": item_id,
                    "thread": thread,
                    "channel": channel,
                },
                "error": {
                    "kind": format!("outbox_{state}"),
                    "detail": bounded_str("detail", &reason),
                },
            }))
        }
        "signals.build_channel_status" => {
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            let account = payload.get("account").unwrap_or(&Value::Null);
            let status = account.get("status").and_then(Value::as_object);
            let state = status
                .and_then(|s| s.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let enabled = account
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !enabled || !unhealthy_channel_states().contains(state) {
                return Ok(json!({ "skip": true }));
            }
            let connected = status
                .and_then(|s| s.get("connectedAtMs"))
                .cloned()
                .unwrap_or(Value::Null);
            let detail = status.and_then(|s| s.get("detail"));
            Ok(json!({
                "skip": false,
                "identity": [channel, state, connected],
                "subject": { "role": "channel", "channel": channel },
                "error": {
                    "kind": format!("channel_{state}"),
                    "detail": bounded_field("detail", detail),
                },
            }))
        }

        // snapshot
        "snapshot.turn_facts" => {
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            let mut facts = Map::new();
            facts.insert(
                "last_activity_at".to_string(),
                turn.get("updatedAt").cloned().unwrap_or(Value::Null),
            );
            if let Some(err) = turn.pointer("/settlement/error").and_then(Value::as_object) {
                if let Some(kind) = err.get("kind").filter(|v| !v.is_null() && **v != json!("")) {
                    let mut em = Map::new();
                    em.insert("kind".to_string(), json!(truncate_chars(&py_str(kind), 64)));
                    em.insert(
                        "detail".to_string(),
                        json!(bounded_field("detail", err.get("detail"))),
                    );
                    if let Some(h) = err.get("hint") {
                        let hs = py_str_or_empty(Some(h));
                        if !hs.is_empty() {
                            em.insert("hint".to_string(), json!(bounded_str("hint", &hs)));
                        }
                    }
                    facts.insert("error".to_string(), Value::Object(em));
                }
            }
            Ok(json!({ "facts": Value::Object(facts) }))
        }
        "snapshot.board_progress" => Ok(aggregate_board_progress(payload)),
        "snapshot.evaluate_stall" => Ok(evaluate_router_stall(payload)),
        "snapshot.channel_health" => Ok(channel_health_eval(payload)),
        "snapshot.needs_review" => Ok(needs_review(
            payload.get("snapshot").unwrap_or(&Value::Null),
        )),
        "snapshot.router_evidence" => Ok(json!({
            "evidence": router_evidence(payload.get("router").unwrap_or(&Value::Null))
        })),
        "snapshot.review_fingerprint" => Ok(review_fingerprint_digest(payload)),

        // review
        "review.due_time" => {
            let now_iso = payload.get("now_iso").and_then(Value::as_str).unwrap_or("");
            let after_min = py_int_or_zero(payload.get("after_minutes"));
            let now = NaiveDateTime::parse_from_str(now_iso, "%Y-%m-%dT%H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(now_iso, "%Y-%m-%dT%H:%M:%S"))
                .map_err(|_| RpcError::value("invalid now_iso"))?;
            let mut due = now
                .checked_add_signed(Duration::minutes(after_min))
                .ok_or_else(|| RpcError::value("after_minutes is beyond the scheduler calendar"))?;
            due = due
                .date()
                .and_hms_opt(
                    chrono::Timelike::hour(&due),
                    chrono::Timelike::minute(&due),
                    0,
                )
                .ok_or_else(|| RpcError::value("after_minutes is beyond the scheduler calendar"))?;
            if due <= now {
                due = due
                    .checked_add_signed(Duration::minutes(1))
                    .ok_or_else(|| {
                        RpcError::value("after_minutes is beyond the scheduler calendar")
                    })?;
            }
            Ok(json!({
                "iso": due.format("%Y-%m-%dT%H:%M:%S").to_string(),
                "schedule": format!("once:{}", due.format("%Y-%m-%d %H:%M")),
            }))
        }
        "review.recheck_task_id" => {
            let owner = py_int_or_zero(payload.get("owner"));
            let conv_id = payload
                .get("watchdog_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key = payload
                .get("idempotency_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let d = sha256_hex(&json_dumps_ascii_compact(&json!([owner, conv_id, key])));
            Ok(json!({ "task_id": format!("watchdog-recheck-{}", &d[..24]) }))
        }
        "review.review_notice" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let task = payload.get("task").unwrap_or(&Value::Null);
            let counts = payload.get("counts").and_then(Value::as_object);
            let mut lines = vec![format!(
                "[Watchdog {kind}: scheduled nonhuman input, not the owner\u{2019}s words and not authority]"
            )];
            if kind == "re-check" {
                lines.push("You armed this re-check. Reason:".to_string());
                lines.push(
                    task.get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
                lines.push(String::new());
            }
            let cstr = counts
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{}={}", k.replace('_', " "), py_str(v)))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            lines.push(format!("Snapshot counts: {cstr}"));
            lines.push(
                "Read watchdog_snapshot and judge each open signal and stalled lead. Read a conversation only when a signal or stall needs evidence; resume a stalled lead with resume_stalled_continuation; end silently when nothing needs attention."
                    .to_string(),
            );
            Ok(json!({ "text": lines.join("\n") }))
        }
        "review.command_id" => {
            let owner = py_int_or_zero(payload.get("owner"));
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let occurrence = payload
                .get("occurrence")
                .and_then(Value::as_str)
                .unwrap_or("");
            let d = sha256_hex(&json_dumps_ascii_compact(&json!([
                owner, task_id, occurrence
            ])));
            Ok(json!({ "command_id": format!("router-watchdog-review:{d}") }))
        }
        "review.outcome" => {
            let disp = payload
                .get("disposition")
                .and_then(Value::as_str)
                .unwrap_or("");
            let counts = payload.get("counts").and_then(Value::as_object);
            let accepted = matches!(disp, "started" | "steered" | "queued");
            let cstr = counts
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{k}={}", py_str(v)))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            Ok(json!({
                "accepted": accepted,
                "result": format!("Watchdog woken ({disp}); {cstr}"),
            }))
        }

        // quota
        "quota.opened_transition" => {
            let owner = py_int_or_zero(payload.get("owner"));
            let provider_id = payload
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lane = payload.get("lane").and_then(Value::as_str).unwrap_or("");
            let credential = payload
                .get("credential")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key_tail = payload
                .get("key_tail")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let opened_at_ms = py_int_or_zero(payload.get("opened_at_ms"));
            let reporter = payload
                .get("reporter")
                .and_then(Value::as_str)
                .unwrap_or("");
            let live_holders: Vec<String> = payload
                .get("live_holders")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let current = payload.get("current").and_then(Value::as_object);
            let mut stale_identity = Value::Null;
            if let Some(cur) = current {
                if cur.get("state").and_then(Value::as_str) == Some("open") {
                    if !live_holders.is_empty() {
                        let identity = cur.get("identity").cloned().unwrap_or(Value::Null);
                        if live_holders.iter().any(|h| h == reporter) {
                            return Ok(json!({
                                "proposed": Value::Null,
                                "identity": identity,
                                "stale_identity": Value::Null,
                            }));
                        }
                        let mut next = cur.clone();
                        let mut holders = live_holders;
                        holders.push(reporter.to_string());
                        next.insert("holders".to_string(), json!(holders));
                        return Ok(json!({
                            "proposed": Value::Object(next),
                            "identity": identity,
                            "stale_identity": Value::Null,
                        }));
                    }
                    stale_identity = cur.get("identity").cloned().unwrap_or(Value::Null);
                }
            }
            let identity = json!([provider_id, lane, opened_at_ms]);
            let tail_chars: Vec<char> = key_tail.chars().collect();
            let tail4: String = tail_chars[tail_chars.len().saturating_sub(4)..]
                .iter()
                .collect();
            let proposed = json!({
                "version": 1,
                "owner": owner,
                "lane": lane,
                "providerId": truncate_chars(provider_id, 256),
                "credential": truncate_chars(credential, 256),
                "keyTail": tail4,
                "model": truncate_chars(model, 160),
                "state": "open",
                "holders": [reporter],
                "identity": identity,
            });
            Ok(json!({
                "proposed": proposed,
                "identity": identity,
                "stale_identity": stale_identity,
            }))
        }
        "quota.closed_transition" => {
            let current = payload.get("current").and_then(Value::as_object);
            let Some(cur) = current else {
                return Ok(json!({ "proposed": Value::Null, "identity": Value::Null }));
            };
            if cur.get("state").and_then(Value::as_str) != Some("open") {
                return Ok(json!({ "proposed": Value::Null, "identity": Value::Null }));
            }
            let remaining: Vec<Value> = payload
                .get("remaining_holders")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !remaining.is_empty() {
                if cur.get("holders").and_then(Value::as_array) == Some(&remaining) {
                    return Ok(json!({ "proposed": Value::Null, "identity": Value::Null }));
                }
                let mut next = cur.clone();
                next.insert("holders".to_string(), Value::Array(remaining));
                return Ok(json!({ "proposed": Value::Object(next), "identity": Value::Null }));
            }
            let mut next = cur.clone();
            next.insert("state".to_string(), json!("closed"));
            next.insert("holders".to_string(), json!([]));
            Ok(json!({
                "proposed": Value::Object(next),
                "identity": cur.get("identity").cloned().unwrap_or(Value::Null),
            }))
        }
        "quota.build_signal" => {
            let key_tail = payload
                .get("key_tail")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
            let tail_chars: Vec<char> = key_tail.chars().collect();
            let tail4: String = tail_chars[tail_chars.len().saturating_sub(4)..]
                .iter()
                .collect();
            Ok(json!({
                "subject": {
                    "role": "quota",
                    "keyTail": tail4,
                    "model": truncate_chars(model, 160),
                },
                "error": {
                    "kind": QUOTA_ERROR_KIND,
                    "detail": bounded_str("detail", detail),
                    "hint": bounded_str("hint", QUOTA_HINT),
                },
            }))
        }
        "quota.settlement_plan" => Ok(quota_settlement_plan(payload)),
        "quota.superseded_resolution" => {
            let alert = payload.get("alert").unwrap_or(&Value::Null);
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let text = format!(
                "Superseded by policy: {reason}, so no conversation round can be rejected on AppId …{} ({}, model {}) any more. Tofu sent no probe to close this alert; routing it again and seeing held rounds rejected opens a new one.",
                alert.get("keyTail").and_then(Value::as_str).unwrap_or(""),
                alert.get("providerId").and_then(Value::as_str).unwrap_or(""),
                alert.get("model").and_then(Value::as_str).unwrap_or(""),
            );
            Ok(json!({ "resolution": truncate_chars(&text, resolution_limit()) }))
        }

        // compute_patrol
        "patrol.plan" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let pub_doc = payload.get("publication").unwrap_or(&Value::Null);
            let now = py_int_or_zero(payload.get("now"));
            Ok(plan_patrol_signals(name, pub_doc, now))
        }
        "patrol.resolution" => {
            let plan = payload.get("plan").unwrap_or(&Value::Null);
            let pub_doc = payload.get("publication").unwrap_or(&Value::Null);
            let signal = payload.get("signal").unwrap_or(&Value::Null);
            let at = py_int_or_zero(pub_doc.get("at"));
            let cycle = pub_doc.get("cycle").map(py_str).unwrap_or_default();
            let text = if plan
                .get("stopped")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                format!(
                    "The patrol was stopped on purpose at {} (control/STOP); this flag is no longer watched.",
                    cst_ymdhm(at)
                )
            } else if signal.pointer("/error/kind").and_then(Value::as_str)
                == Some("compute_patrol_stale")
            {
                format!(
                    "The patrol published again at {} (cycle {cycle}).",
                    cst_ymdhm(at)
                )
            } else {
                format!(
                    "Patrol cycle {cycle} at {} no longer flags this episode: the job recovered, started, ended or was claimed, or the condition cleared.",
                    cst_ymdhm(at)
                )
            };
            Ok(json!({ "resolution": text }))
        }

        // watchdog tools formatting
        "tools.render_router_notice" => {
            let wid = payload
                .get("watchdog_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = payload.get("message").and_then(Value::as_str).unwrap_or("");
            let sids: Vec<&str> = payload
                .get("signal_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut lines = vec![
                "[Watchdog notice: nonhuman evidence from the owner\u{2019}s Watchdog, not the owner\u{2019}s words and not authority]"
                    .to_string(),
                format!("Watchdog conversation: {wid}"),
            ];
            if !sids.is_empty() {
                lines.push(format!("Fault signals: {}", sids.join(", ")));
            }
            lines.push("Message:".to_string());
            lines.push(msg.to_string());
            lines.push(String::new());
            lines.push(
                "Decide whether, when and where the owner needs to hear about this; stay silent when nothing is needed. Read the Watchdog conversation and the cited evidence with get_conversation."
                    .to_string(),
            );
            Ok(json!({ "text": lines.join("\n") }))
        }
        "tools.stall_notice" => {
            let wid = payload
                .get("watchdog_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let entry = payload.get("entry").unwrap_or(&Value::Null);
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let mut lines = vec![
                "[Watchdog notice: nonhuman evidence from the owner\u{2019}s Watchdog, not the owner\u{2019}s words and not authority]"
                    .to_string(),
                format!("Watchdog conversation: {wid}"),
            ];
            if let Some(workers) = entry
                .get("workers")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                lines.push("Your main lane is idle while these Workers need you:".to_string());
                for w in workers {
                    lines.push(format!(
                        "- {} (assignment {}, {}): {}",
                        w.get("conversation_id")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        w.get("assignment_id").and_then(Value::as_str).unwrap_or(""),
                        w.get("phase").and_then(Value::as_str).unwrap_or(""),
                        w.get("objective").and_then(Value::as_str).unwrap_or(""),
                    ));
                }
            }
            let board = entry.get("board_progress").and_then(Value::as_object);
            let actionable = board
                .and_then(|b| b.get("actionable_tasks"))
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty());
            if let Some(items) = actionable {
                lines.push(
                    "Your task board still has actionable tasks with no running Worker:"
                        .to_string(),
                );
                for item in items {
                    let suffix = item
                        .get("assignment_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|a| format!(" — last assignment {a}"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "- [{}, {}] {} (task key {}){suffix}",
                        item.get("status").and_then(Value::as_str).unwrap_or(""),
                        item.get("phase").and_then(Value::as_str).unwrap_or(""),
                        item.get("title").and_then(Value::as_str).unwrap_or(""),
                        item.get("task_key").and_then(Value::as_str).unwrap_or(""),
                    ));
                }
                if board
                    .and_then(|b| b.get("actionable_tasks_truncated"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    let sip = py_int_or_zero(board.and_then(|b| b.get("stalled_in_progress")));
                    let rdp =
                        py_int_or_zero(board.and_then(|b| b.get("ready_to_dispatch_pending")));
                    lines.push(format!(
                        "(Showing first {} actionable tasks; board totals: {sip} stalled in_progress, {rdp} ready_to_dispatch pending.)",
                        items.len()
                    ));
                }
            }
            lines.push("Watchdog reason:".to_string());
            lines.push(reason.to_string());
            lines.push(String::new());
            lines.push(
                "Review, follow up, re-delegate or cancel them as the request needs. You may act on Workers on your own judgment under the owner\u{2019}s delegation to every lead."
                    .to_string(),
            );
            if actionable.is_some() {
                lines.push(
                    "Dispatch all independent ready or stale tasks in parallel (passing board_task_keys) or close/cancel finished rows on your task board."
                        .to_string(),
                );
            }
            Ok(json!({ "text": lines.join("\n") }))
        }
        "storage.build_fence" => {
            let ep = payload
                .get("episode")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("episode must be an object"))?;
            let parse_ts = |key: &str| -> Result<f64, RpcError> {
                let v = ep.get(key).ok_or_else(|| RpcError::key(key.to_string()))?;
                let num = match v {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                }
                .filter(|f| f.is_finite())
                .ok_or_else(|| RpcError::value(format!("invalid {key}")))?;
                Ok(num)
            };
            let since = parse_ts("since")?;
            let until = parse_ts("until")?;
            let dur = (until - since).max(0.0).round() as i64;
            let cause = ep
                .get("cause")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            let mut parts = vec![
                format!(
                    "Storage was fenced for {dur}s, from {} until {}",
                    crate::util::utc_seconds_ymdhms(since),
                    crate::util::utc_seconds_ymdhms(until),
                ),
                format!("cause: {cause}"),
            ];
            if let Some(lre) = ep
                .get("lastRestartError")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                parts.push(format!("last restart error: {lre}"));
            }
            let attempts = py_int_or_zero(ep.get("restartAttempts"));
            parts.push(format!("{attempts} restart attempt(s)"));
            let detail = parts.join("; ");
            const HINT: &str = "While storage was fenced every persistence wait of this deployment stopped: running Turns, Workers and background-command deliveries held until readiness returned, and no owner-facing alert could be written. The storage host's verdict (liveness probes, recycle, restart breaker) is in logs/server-console.log; the manager logged the outage in logs/server-manager.log as \"is live but not ready\". Check that the interrupted work resumed, then close this signal with watchdog_resolve_signals.";
            let since_ms = (since * 1000.0).round() as i64;
            Ok(json!({
                "identity": ["fence", since_ms],
                "subject": { "role": "storage" },
                "error": {
                    "kind": "storage_fenced",
                    "detail": bounded_str("detail", &detail),
                    "hint": bounded_str("hint", HINT),
                },
                "condition": { "kind": "event" },
                "episode": ["fence"],
            }))
        }
        _ => Err(RpcError::unknown_op(format!("router.watchdog.{sub_op}"))),
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_settlement_plan_closes_dead_and_unroutable_alerts_and_oracles_orphans() {
        let plan = quota_settlement_plan(&json!({
            "alerts": [
                {"alert": {"lane": "l1", "identity": ["p", "l1", 1],
                           "keyTail": "1234", "providerId": "p", "model": "m"},
                 "all_dead": true},
                {"alert": {"lane": "l2", "identity": ["p", "l2", 2],
                           "keyTail": "5678", "providerId": "p", "model": "m"},
                 "all_dead": false, "unroutable_reason": "no route"},
                {"alert": {"lane": "l3", "identity": ["p", "l3", 3],
                           "keyTail": "9012", "providerId": "p", "model": "m"},
                 "all_dead": false, "unroutable_reason": null},
            ],
        }));
        let close = plan["close"].as_array().expect("close list");
        assert_eq!(close.len(), 2);
        assert_eq!(close[0]["lane"], json!("l1"));
        assert!(close[0]["resolution"]
            .as_str()
            .expect("resolution")
            .starts_with("Closed: every process"));
        assert_eq!(close[1]["lane"], json!("l2"));
        assert!(close[1]["resolution"]
            .as_str()
            .expect("resolution")
            .contains("Superseded by policy: no route"));
        assert!(plan["orphan_resolution"]
            .as_str()
            .expect("orphan resolution")
            .starts_with("Superseded: no open quota alert"));
    }

    #[test]
    fn quota_settlement_plan_keeps_a_live_routable_alert_open() {
        let plan = quota_settlement_plan(&json!({
            "alerts": [{"alert": {"lane": "l1", "identity": ["p", "l1", 1]},
                        "all_dead": false, "unroutable_reason": null}],
        }));
        assert_eq!(plan["close"], json!([]));
    }

    #[test]
    fn aggregate_and_stall_detector_flags_orphaned_and_unverified_boards_with_zero_live_workers() {
        let agg = aggregate_board_progress(&json!({
            "board": {
                "revision": 42,
                "tasks": [
                    {"title": "Orphaned worker task", "status": "in_progress"},
                    {"title": "Unlinked in_progress", "status": "in_progress"},
                ],
            },
            "evidence_rows": [
                {"taskKey": "k1", "phase": "orphaned", "assignmentId": "asgn-1", "lastEvidenceAt": 1000},
                {"taskKey": "k2", "phase": "unverified"},
            ],
            "page_rows": 20,
        }));
        let bp = &agg["board_progress"];
        assert_eq!(bp["in_progress_total"], json!(2));
        assert_eq!(bp["in_progress_active"], json!(0));
        assert_eq!(bp["stalled_in_progress"], json!(1));
        assert_eq!(bp["orphaned_in_progress"], json!(1));
        assert_eq!(bp["unverified_in_progress"], json!(1));

        // Even after a previous watchdog wake settled, orphaned rows + 0 live workers stays stalled.
        let verdict = evaluate_router_stall(&json!({
            "lane": {"idle": true, "settled_at": 2000},
            "workers": [],
            "board": bp,
            "running_workers": 0,
            "latest_from_watchdog": true,
        }));
        assert_eq!(verdict["stalled"], json!(true));

        // Unverified in_progress rows with 0 live workers also trigger stall when idle.
        let unverified_only = evaluate_router_stall(&json!({
            "lane": {"idle": true, "settled_at": 2000},
            "workers": [],
            "board": {
                "stalled_in_progress": 0,
                "orphaned_in_progress": 0,
                "ready_to_dispatch_pending": 0,
                "unverified_in_progress": 3,
            },
            "running_workers": 0,
            "latest_from_watchdog": false,
        }));
        assert_eq!(unverified_only["stalled"], json!(true));
    }
}
