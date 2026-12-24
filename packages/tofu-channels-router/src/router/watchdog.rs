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

/// Single canonical predicate identifying throwaway automated probe / live-E2E
/// test conversations that must never pollute Watchdog alerts or owner IM
/// briefings across `tofu-core-rs`, `tofu-front-rs`, and `tofu-channels-router`.
pub fn is_ephemeral_probe_conversation_id(conv_id: &str) -> bool {
    let lower = conv_id.trim().to_ascii_lowercase();
    lower.starts_with("live-e2e-")
        || lower.starts_with("final-e2e-")
        || lower.starts_with("probe-")
        || lower.starts_with("probe2-")
        || lower.starts_with("ag-auto-")
        || lower.starts_with("ag-live-")
        || lower.starts_with("ag-prev-")
        || lower.starts_with("ag-notools-")
        || lower.starts_with("codex-live-")
}

/// Normalized representation of an open Watchdog fault signal parsed uniformly
/// from BOTH the live flat `watchdog.signals.v1` schema (`kind`, `code`,
/// `detail`, `conversation_id`, `role`, `project_path`, `occurrences`,
/// `last_seen_ms`) AND the legacy/contract nested schema (`error.{kind,detail}`,
/// `subject.{conversationId,projectPath,channel,role}`, `createdAt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFaultSignal {
    pub signal_id: String,
    pub raw_kind: String,
    pub code: String,
    /// Specific semantic error class (e.g. `"quota"`, `"auth"`, `"provider_timeout"`,
    /// `"channel_disconnected"`), never a bare fallback `"fault"`.
    pub semantic_kind: String,
    /// Single-line sanitized owner-readable detail (empty when absent).
    pub detail: String,
    pub conversation_id: String,
    pub project_path: String,
    pub channel: String,
    pub role: String,
    pub occurrences: u64,
    pub last_seen_ms: i64,
}

fn value_is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn parse_signal_ts_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        return if n <= 0 {
            None
        } else if n < 1_000_000_000_000 {
            Some(n.saturating_mul(1000))
        } else {
            Some(n)
        };
    }
    if let Some(f) = v.as_f64() {
        if f > 0.0 && f.is_finite() {
            return Some(if f < 1_000_000_000_000.0 {
                (f * 1000.0) as i64
            } else {
                f as i64
            });
        }
    }
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(n) = s.parse::<i64>() {
            if n > 0 {
                return Some(if n < 1_000_000_000_000 {
                    n.saturating_mul(1000)
                } else {
                    n
                });
            }
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

fn is_generic_fault_kind(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "" | "fault"
            | "signal"
            | "unknown"
            | "error"
            | "generic"
            | "turn_failure"
            | "embedded_turn_failure"
            | "turn_failed"
            | "attempt_failure"
    )
}

fn first_meaningful_line(raw: &str) -> String {
    let cleaned = sanitize_owner_copy(raw);
    cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_owned()
}

/// Parse one Watchdog fault signal from either the flat live schema or the
/// nested contract schema. Returns `None` for closed/resolved records,
/// ephemeral probe conversations, or contextless empty stubs that would
/// otherwise render as meaningless `• fault` lines.
pub fn parse_fault_signal(sig: &Value) -> Option<ParsedFaultSignal> {
    let obj = sig.as_object()?;
    if value_is_truthy(obj.get("resolvedAt")) || value_is_truthy(obj.get("resolved_at")) {
        return None;
    }
    if let Some(status) = obj.get("status").and_then(Value::as_str).map(str::trim) {
        if !status.is_empty() && !status.eq_ignore_ascii_case("open") {
            return None;
        }
    }

    let conversation_id = sig
        .pointer("/subject/conversationId")
        .or_else(|| sig.pointer("/subject/conversation_id"))
        .or_else(|| obj.get("conversation_id"))
        .or_else(|| obj.get("conversationId"))
        .or_else(|| obj.get("targetConversationId"))
        .or_else(|| obj.get("sourceConversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if is_ephemeral_probe_conversation_id(&conversation_id) {
        return None;
    }

    let nested_kind = sig
        .pointer("/error/kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let top_code = sig
        .pointer("/error/code")
        .or_else(|| obj.get("code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let top_kind = obj
        .get("kind")
        .or_else(|| obj.get("signalKind"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    let semantic_kind = [nested_kind, top_code, top_kind]
        .into_iter()
        .find(|s| !is_generic_fault_kind(s))
        .or_else(|| {
            [nested_kind, top_code, top_kind].into_iter().find(|s| {
                !s.is_empty()
                    && !matches!(
                        s.to_ascii_lowercase().as_str(),
                        "fault" | "signal" | "unknown"
                    )
            })
        })
        .unwrap_or("")
        .to_ascii_lowercase();

    let raw_detail = sig
        .pointer("/error/detail")
        .or_else(|| sig.pointer("/error/message"))
        .or_else(|| obj.get("detail"))
        .or_else(|| obj.get("summary"))
        .or_else(|| obj.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = first_meaningful_line(raw_detail);

    // Reject contextless stubs (e.g. non-signal records or empty records with
    // neither a classified kind/code nor any detail) so we never emit `• fault`.
    if semantic_kind.is_empty() && detail.is_empty() {
        return None;
    }

    let raw_project = sig
        .pointer("/subject/projectPath")
        .or_else(|| sig.pointer("/subject/project_path"))
        .or_else(|| obj.get("projectPath"))
        .or_else(|| obj.get("project_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let project_path =
        if raw_project.contains(".tofu-watchdog") || raw_project.contains("/data/router/") {
            String::new()
        } else {
            raw_project.to_owned()
        };

    let channel = sig
        .pointer("/subject/channel")
        .or_else(|| obj.get("channel"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let role = sig
        .pointer("/subject/role")
        .or_else(|| obj.get("role"))
        .or_else(|| obj.get("session_role"))
        .or_else(|| obj.get("sessionRole"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let signal_id = obj
        .get("id")
        .or_else(|| obj.get("signalId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let occurrences = obj
        .get("occurrences")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let last_seen_ms = [
        "last_seen_ms",
        "updatedAtMs",
        "createdAtMs",
        "createdAt",
        "last_seen_at",
        "updated_at",
        "created_at",
    ]
    .into_iter()
    .find_map(|k| parse_signal_ts_ms(obj.get(k)))
    .unwrap_or(0);

    Some(ParsedFaultSignal {
        signal_id,
        raw_kind: if !nested_kind.is_empty() {
            nested_kind.to_owned()
        } else {
            top_kind.to_owned()
        },
        code: top_code.to_owned(),
        semantic_kind,
        detail,
        conversation_id,
        project_path,
        channel,
        role,
        occurrences,
        last_seen_ms,
    })
}

impl ParsedFaultSignal {
    /// True when the fault represents an individual L2 worker conversation.
    pub fn is_worker_conversation(&self) -> bool {
        self.role.eq_ignore_ascii_case("worker") || self.conversation_id.starts_with("worker-")
    }

    /// True when the fault class represents owner-actionable infrastructure /
    /// provider account / external channel / compute-patrol trouble (where the
    /// owner may need to top up quota, re-authorize OAuth, or reconnect a channel).
    pub fn is_infrastructure_or_account_fault(&self) -> bool {
        let k = self.semantic_kind.as_str();
        matches!(
            k,
            "quota"
                | "quota_exceeded"
                | "billing_stop"
                | "billing"
                | "production_quota_contention"
                | "auth"
                | "unauthorized"
                | "authentication"
                | "credential_rejected"
                | "oauth_expired"
                | "compute_job_hung"
                | "compute_job_queued_stale"
                | "compute_patrol_degraded"
                | "compute_patrol_stale"
        ) || k.starts_with("channel_")
            || k.starts_with("outbox_")
            || !self.channel.is_empty()
    }

    /// True when this fault is critical enough to pierce overnight quiet hours
    /// (account auth/billing stop, external channel outage, or bound lead failure).
    pub fn is_urgent_for_quiet_hours(&self) -> bool {
        let k = self.semantic_kind.as_str();
        matches!(
            k,
            "billing_stop"
                | "auth"
                | "unauthorized"
                | "authentication"
                | "credential_rejected"
                | "oauth_expired"
        ) || k.starts_with("channel_")
            || k.starts_with("outbox_")
            || !self.channel.is_empty()
    }
}

/// Human-readable localized category label for a normalized `semantic_kind`
/// (never bare `"fault"` or raw snake_case when a known class applies).
pub fn fault_kind_display_title(semantic_kind: &str, is_en: bool) -> String {
    match semantic_kind.trim().to_ascii_lowercase().as_str() {
        "quota" | "quota_exceeded" | "billing_stop" | "billing" | "production_quota_contention" => {
            if is_en {
                "Model quota or billing exhausted".to_owned()
            } else {
                "模型配额或余额不足".to_owned()
            }
        }
        "ratelimit" | "rate_limit" | "too_many_requests" => {
            if is_en {
                "Model provider rate-limited".to_owned()
            } else {
                "模型接口触发限流".to_owned()
            }
        }
        "auth" | "unauthorized" | "authentication" | "credential_rejected" | "oauth_expired" => {
            if is_en {
                "Provider credential invalid (re-auth needed)".to_owned()
            } else {
                "模型凭据失效，需重新授权".to_owned()
            }
        }
        "provider_timeout" | "timeout" | "gateway_timeout" | "upstream_timeout" => {
            if is_en {
                "Model provider timed out".to_owned()
            } else {
                "模型服务响应超时".to_owned()
            }
        }
        "bad_request" | "invalid_request" | "invalid_argument" => {
            if is_en {
                "Model request rejected".to_owned()
            } else {
                "模型请求参数异常".to_owned()
            }
        }
        "abnormal_stop" | "premature_close" | "stream_aborted" => {
            if is_en {
                "Model response ended abnormally".to_owned()
            } else {
                "模型输出异常中断".to_owned()
            }
        }
        "dag_checkpoint_failed" => {
            if is_en {
                "Task checkpoint failed".to_owned()
            } else {
                "任务检查点提交失败".to_owned()
            }
        }
        "database_forbidden" | "database_integrity" | "storage_error" | "storage_unavailable" => {
            if is_en {
                "Local storage error".to_owned()
            } else {
                "本地存储读写异常".to_owned()
            }
        }
        s if s.starts_with("channel_") || s.starts_with("outbox_") => {
            if is_en {
                "External channel connection or delivery error".to_owned()
            } else {
                "外部通道连接或发送异常".to_owned()
            }
        }
        "compute_job_hung"
        | "compute_job_queued_stale"
        | "compute_patrol_degraded"
        | "compute_patrol_stale" => {
            if is_en {
                "Compute job or patrol anomaly".to_owned()
            } else {
                "算力任务或巡检异常".to_owned()
            }
        }
        "internal"
        | "turn_failure"
        | "embedded_turn_failure"
        | "turn_failed"
        | "attempt_failure"
        | "generic" => {
            if is_en {
                "Background execution error".to_owned()
            } else {
                "后台任务执行异常".to_owned()
            }
        }
        "" | "fault" | "signal" | "unknown" => {
            if is_en {
                "Execution issue".to_owned()
            } else {
                "运行异常".to_owned()
            }
        }
        other => {
            let pretty = other.replace('_', " ");
            if is_en {
                format!("Execution issue ({pretty})")
            } else {
                format!("运行异常（{pretty}）")
            }
        }
    }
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
    let is_en = crate::router::digest_messages::normalize_language(Some(lang)) == "en";
    let parsed = parse_fault_signal(signal);
    let semantic_kind = parsed
        .as_ref()
        .map(|p| p.semantic_kind.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| signal.pointer("/error/kind").and_then(Value::as_str))
        .or_else(|| signal.get("code").and_then(Value::as_str))
        .or_else(|| signal.get("kind").and_then(Value::as_str))
        .unwrap_or("");
    let detail = parsed
        .as_ref()
        .map(|p| p.detail.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            sanitize_owner_copy(
                signal
                    .pointer("/error/detail")
                    .or_else(|| signal.get("detail"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        });
    let subject_channel = parsed
        .as_ref()
        .map(|p| p.channel.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            signal
                .pointer("/subject/channel")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let subject_project = parsed
        .as_ref()
        .map(|p| p.project_path.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            signal
                .pointer("/subject/projectPath")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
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

    let kind_title = fault_kind_display_title(semantic_kind, is_en);
    let title = if is_en {
        format!("Watchdog alert: {kind_title}")
    } else {
        format!("系统监控告警：{kind_title}")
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

/// Mirror of `tofu_turn_lifecycle::progress::blocker_requires_owner_reply`
/// (this crate does not depend on tofu-turn-lifecycle): a `needs_external_resource`
/// whose text names the owner's own act — an answer/choice/confirmation in
/// this conversation, an explicit owner-only marker, or an owner account step
/// (activate/register/bind/sign in) — is an owner decision, never an
/// autonomously recheckable external wait.
fn blocker_requires_owner_reply(blocker: &Map<String, Value>) -> bool {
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

    // Optional live open question IDs supplied by snapshot caller so fabricated
    // or resolved `needs_owner_decision.questionId` values are cross-checked
    // deterministically even if an upstream evidence row still said `waiting`.
    let active_question_ids: Option<BTreeSet<String>> = payload
        .get("open_question_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .or_else(|| {
            payload
                .get("open_questions")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|q| {
                            q.get("guidanceId")
                                .or_else(|| q.get("questionId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        })
                        .collect()
                })
        });

    let dependency_phases: Option<&Map<String, Value>> =
        payload.get("dependency_phases").and_then(Value::as_object);

    let mut in_progress_total = 0usize;
    let mut in_progress_active = 0usize;
    let mut stalled_in_progress = 0usize;
    let mut orphaned_in_progress = 0usize;
    let mut unverified_in_progress = 0usize;
    let mut ready_to_dispatch_pending = 0usize;
    let mut dangling_decision_pending = 0usize;
    let mut orphaned_pending_dispatch = 0usize;
    let mut recheckable_external_wait = 0usize;
    let mut terminal_limit_pending = 0usize;
    let mut owner_decision_pending = 0usize;
    let mut owner_action_pending = 0usize;
    let mut dependency_pending = 0usize;
    let mut actionable: Vec<Value> = Vec::new();
    let mut recheckable_external_tasks: Vec<Value> = Vec::new();
    let mut newest_stall_at: Option<i64> = None;

    for (task, ev) in tasks.iter().zip(evidence_rows.iter()) {
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        let phase = ev.get("phase").and_then(Value::as_str).unwrap_or("");
        let wait_kind = ev.get("waitKind").and_then(Value::as_str).unwrap_or("");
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
        } else if status == "pending" {
            let blocker = task.get("blocker").and_then(Value::as_object);
            let bkind = blocker
                .and_then(|b| b.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_dangling_decision = phase == "dangling_decision"
                || wait_kind == "dangling_decision"
                || (bkind == "needs_owner_decision" && {
                    let qid = blocker
                        .and_then(|b| b.get("questionId"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    qid.is_empty()
                        || active_question_ids
                            .as_ref()
                            .is_some_and(|qs| !qs.contains(qid))
                });
            let is_orphaned_pending = phase == "orphaned"
                || wait_kind == "orphaned_dispatch"
                || (bkind == "active_dispatch"
                    && matches!(phase, "orphaned" | "ended" | "delivered"));
            let is_terminal_limit = phase == "limit"
                || wait_kind == "terminal_limit"
                || (bkind == "needs_external_resource"
                    && blocker.and_then(|b| b.get("unavailable")) == Some(&Value::Bool(true)));
            let is_recheckable_external = !is_terminal_limit
                && !blocker.is_some_and(blocker_requires_owner_reply)
                && (wait_kind == "external_resource" || bkind == "needs_external_resource");
            let is_promoted_dependency = bkind == "blocked_by_dependency" && {
                let dep_aid = blocker
                    .and_then(|b| b.get("assignmentId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                dep_aid.is_empty()
                    || dependency_phases
                        .and_then(|m| m.get(dep_aid))
                        .and_then(Value::as_str)
                        .is_some_and(|p| {
                            matches!(
                                p.trim(),
                                "awaiting_review"
                                    | "awaiting_delivery"
                                    | "delivered"
                                    | "held"
                                    | "ended"
                                    | "orphaned"
                                    | "completed"
                                    | "done"
                                    | "failed"
                                    | "cancelled"
                                    | "aborted"
                                    | "rejected"
                                    | "blocked"
                                    | "landed"
                            )
                        })
            };

            if is_dangling_decision {
                dangling_decision_pending += 1;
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
                item.insert("phase".to_string(), json!("dangling_decision"));
                item.insert("wait_kind".to_string(), json!("dangling_decision"));
                if let Some(qid) = blocker
                    .and_then(|b| b.get("questionId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("question_id".to_string(), json!(qid));
                }
                if let Some(q) = blocker
                    .and_then(|b| b.get("question"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("question".to_string(), json!(truncate_chars(q, 200)));
                }
                actionable.push(Value::Object(item));
            } else if is_orphaned_pending {
                orphaned_pending_dispatch += 1;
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
                item.insert("phase".to_string(), json!("orphaned"));
                item.insert("wait_kind".to_string(), json!("orphaned_dispatch"));
                let aid = ev
                    .get("assignmentId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        blocker
                            .and_then(|b| b.get("assignmentId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    });
                if let Some(aid) = aid {
                    item.insert("assignment_id".to_string(), json!(aid));
                }
                actionable.push(Value::Object(item));
            } else if phase == "ready_to_dispatch"
                || wait_kind == "ready_to_dispatch"
                || is_promoted_dependency
            {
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
                item.insert("phase".to_string(), json!("ready_to_dispatch"));
                item.insert("wait_kind".to_string(), json!("ready_to_dispatch"));
                if let Some(aid) = ev
                    .get("assignmentId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("assignment_id".to_string(), json!(aid));
                }
                actionable.push(Value::Object(item));
            } else if is_recheckable_external {
                recheckable_external_wait += 1;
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
                item.insert("wait_kind".to_string(), json!("external_resource"));
                if let Some(res) = blocker
                    .and_then(|b| b.get("resource"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("resource".to_string(), json!(truncate_chars(res, 160)));
                }
                if let Some(chk) = blocker
                    .and_then(|b| b.get("check"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("check".to_string(), json!(truncate_chars(chk, 200)));
                }
                if let Some(act) = blocker
                    .and_then(|b| b.get("ownerAction"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    item.insert("owner_action".to_string(), json!(truncate_chars(act, 200)));
                }
                recheckable_external_tasks.push(Value::Object(item));
            } else if is_terminal_limit {
                terminal_limit_pending += 1;
            } else if bkind == "needs_external_resource"
                && blocker.is_some_and(blocker_requires_owner_reply)
                || wait_kind == "owner_action"
            {
                owner_action_pending += 1;
            } else if bkind == "needs_owner_decision" || wait_kind == "owner_decision" {
                owner_decision_pending += 1;
            } else if bkind == "blocked_by_dependency" || wait_kind == "dependency" {
                dependency_pending += 1;
            }
        }
    }

    let truncated = actionable.len() > page_rows;
    actionable.truncate(page_rows);
    let recheckable_truncated = recheckable_external_tasks.len() > page_rows;
    recheckable_external_tasks.truncate(page_rows);
    json!({
        "board_progress": {
            "revision": board.get("revision").cloned().unwrap_or(Value::Null),
            "in_progress_total": in_progress_total,
            "in_progress_active": in_progress_active,
            "stalled_in_progress": stalled_in_progress,
            "orphaned_in_progress": orphaned_in_progress,
            "unverified_in_progress": unverified_in_progress,
            "ready_to_dispatch_pending": ready_to_dispatch_pending,
            "dangling_decision_pending": dangling_decision_pending,
            "orphaned_pending_dispatch": orphaned_pending_dispatch,
            "recheckable_external_wait": recheckable_external_wait,
            "terminal_limit_pending": terminal_limit_pending,
            "owner_decision_pending": owner_decision_pending,
            "owner_action_pending": owner_action_pending,
            "dependency_pending": dependency_pending,
            "actionable_tasks": actionable,
            "actionable_tasks_truncated": truncated,
            "recheckable_external_tasks": recheckable_external_tasks,
            "recheckable_external_tasks_truncated": recheckable_truncated,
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
    let external_recheck_completed = payload
        .get("external_recheck_completed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let external_rechecked_at = payload.get("external_rechecked_at").and_then(Value::as_i64);

    let idle = lane.get("idle").and_then(Value::as_bool).unwrap_or(false);
    let settled_at = lane.get("settled_at").and_then(Value::as_i64);

    let mut board_stalled = false;
    let mut needs_external_recheck = false;
    let mut recheck_reason: Value = Value::Null;
    if idle {
        if let Some(b) = board {
            let sip = py_int_or_zero(b.get("stalled_in_progress"));
            let rdp = py_int_or_zero(b.get("ready_to_dispatch_pending"));
            let orphaned = py_int_or_zero(b.get("orphaned_in_progress"));
            let unverified = py_int_or_zero(b.get("unverified_in_progress"));
            let ddp = py_int_or_zero(b.get("dangling_decision_pending"));
            let opd = py_int_or_zero(b.get("orphaned_pending_dispatch"));
            let rew = py_int_or_zero(b.get("recheckable_external_wait"));
            if sip > 0
                || rdp > 0
                || orphaned > 0
                || ddp > 0
                || opd > 0
                || (unverified > 0 && running_workers == 0)
            {
                let newest = b.get("newest_stall_at").and_then(Value::as_i64);
                let fresh_after_turn = newest.is_some_and(|n| settled_at.is_none_or(|s| n > s));
                let stranded_idle = running_workers == 0 && !latest_from_watchdog;
                // If a previous watchdog wake settled without starting any worker
                // while ready/stalled/orphaned/dangling tasks remain open, keep flagging the
                // stall rather than silently stranding the board forever.
                let watchdog_failed_to_start_work =
                    running_workers == 0 && latest_from_watchdog && settled_at.is_some();
                board_stalled = orphaned > 0
                    || ddp > 0
                    || opd > 0
                    || fresh_after_turn
                    || stranded_idle
                    || watchdog_failed_to_start_work;
            }
            // Pure structural external-wait recheck transition (Principle 5: zero
            // magic timeout constants): idle coordinator with a settled turn,
            // actionable `needs_external_resource` wait(s), and no recheck wake
            // completed since the turn settled.
            let already_rechecked = external_recheck_completed
                || external_rechecked_at.is_some_and(|r| settled_at.is_some_and(|s| r >= s));
            if rew > 0 && settled_at.is_some() && !latest_from_watchdog && !already_rechecked {
                needs_external_recheck = true;
                recheck_reason = json!(format!(
                    "The lead\u{2019}s main lane is idle with {rew} actionable external-resource wait(s) that have not been re-checked since its last settled turn."
                ));
            }
        }
    }

    if !idle || (workers.is_empty() && !board_stalled) {
        return json!({
            "stalled": false,
            "stall_reason": Value::Null,
            "needs_external_recheck": needs_external_recheck,
            "recheck_reason": recheck_reason,
        });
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
            let ddp = py_int_or_zero(b.get("dangling_decision_pending"));
            let opd = py_int_or_zero(b.get("orphaned_pending_dispatch"));
            if orphaned > 0 {
                counts.push(format!("{orphaned} orphaned in_progress"));
            }
            if opd > 0 {
                counts.push(format!("{opd} orphaned pending dispatch"));
            }
            if ddp > 0 {
                counts.push(format!("{ddp} dangling_decision pending"));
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
        "needs_external_recheck": needs_external_recheck,
        "recheck_reason": recheck_reason,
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
    let recheckable_external_waits = routers
        .iter()
        .filter(|r| {
            r.get("needs_external_recheck")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();

    let mut counts = Map::new();
    counts.insert("stalled_leads".to_string(), json!(stalled_leads));
    counts.insert(
        "open_signals".to_string(),
        json!(open_signals_len + usize::from(has_next)),
    );
    counts.insert("outbox_attention".to_string(), json!(outbox_len));
    counts.insert("unhealthy_channels".to_string(), json!(unhealthy_channels));
    counts.insert("unreadable_routers".to_string(), json!(unreadable_routers));
    if recheckable_external_waits > 0 {
        counts.insert(
            "recheckable_external_waits".to_string(),
            json!(recheckable_external_waits),
        );
    }
    json!({ "counts": Value::Object(counts) })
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
    let stalled = router
        .get("stalled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let needs_recheck = router
        .get("needs_external_recheck")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !stalled && !needs_recheck {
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
    if stalled {
        entry.insert("stalled".to_string(), json!(true));
        entry.insert(
            "stall_reason".to_string(),
            json!(ev_text(router.get("stall_reason"))),
        );
    }
    if needs_recheck {
        entry.insert("needs_external_recheck".to_string(), json!(true));
    }
    entry.insert(
        "lead_turn".to_string(),
        router
            .get("lead_turn")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    entry.insert("workers".to_string(), json!(workers));
    let mut board_ev = Map::new();
    board_ev.insert(
        "revision".to_string(),
        board
            .and_then(|b| b.get("revision"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert(
        "stalled_in_progress".to_string(),
        board
            .and_then(|b| b.get("stalled_in_progress"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert(
        "ready_to_dispatch_pending".to_string(),
        board
            .and_then(|b| b.get("ready_to_dispatch_pending"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert(
        "dangling_decision_pending".to_string(),
        board
            .and_then(|b| b.get("dangling_decision_pending"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert(
        "orphaned_pending_dispatch".to_string(),
        board
            .and_then(|b| b.get("orphaned_pending_dispatch"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert(
        "recheckable_external_wait".to_string(),
        board
            .and_then(|b| b.get("recheckable_external_wait"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert(
        "newest_stall_at".to_string(),
        board
            .and_then(|b| b.get("newest_stall_at"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    board_ev.insert("actionable".to_string(), json!(actionable));
    entry.insert("board".to_string(), Value::Object(board_ev));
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
                "Read watchdog_snapshot and judge each open signal, stalled lead, dangling decision, orphaned dispatch, and recheckable external-resource wait. Read a conversation only when a signal or stall needs evidence; resume a stalled lead with resume_stalled_continuation and trigger read-only probe re-checks for idle external waits; end silently when nothing needs attention."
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
                    let suffix = if let Some(aid) = item
                        .get("assignment_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        format!(" — last assignment {aid}")
                    } else if let Some(qid) = item
                        .get("question_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        format!(" — unlinked questionId {qid} (no active ask_human card)")
                    } else {
                        String::new()
                    };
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
                    let ddp =
                        py_int_or_zero(board.and_then(|b| b.get("dangling_decision_pending")));
                    let opd =
                        py_int_or_zero(board.and_then(|b| b.get("orphaned_pending_dispatch")));
                    lines.push(format!(
                        "(Showing first {} actionable tasks; board totals: {sip} stalled in_progress, {rdp} ready_to_dispatch pending, {ddp} dangling_decision pending, {opd} orphaned pending dispatch.)",
                        items.len()
                    ));
                }
            }
            let recheckable = board
                .and_then(|b| b.get("recheckable_external_tasks"))
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty());
            if let Some(ext_items) = recheckable {
                lines.push(
                    "Your task board has actionable external-resource waits ready for a read-only readiness probe:"
                        .to_string(),
                );
                for item in ext_items {
                    let res = item
                        .get("resource")
                        .and_then(Value::as_str)
                        .unwrap_or("external resource");
                    let chk = item
                        .get("check")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|c| format!(" (check: {c})"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "- [external_resource] {} (task key {}) — awaiting {res}{chk}",
                        item.get("title").and_then(Value::as_str).unwrap_or(""),
                        item.get("task_key").and_then(Value::as_str).unwrap_or(""),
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
                    "Dispatch all independent ready or stale tasks in parallel (passing board_task_keys), open a real ask_human card or unblock any dangling_decision row, and close/cancel finished rows on your task board."
                        .to_string(),
                );
            }
            if recheckable.is_some() {
                lines.push(
                    "Run each external wait\u{2019}s proving read-only check now; if ready, resume immediately, or archive permanent limits with prune_limits."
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

    #[test]
    fn aggregate_and_stall_detector_catch_dangling_decisions_orphaned_pending_and_recheckable_waits(
    ) {
        let agg = aggregate_board_progress(&json!({
            "board": {
                "revision": 9,
                "tasks": [
                    {
                        "title": "Dangling decision row",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_owner_decision",
                            "questionId": "paper3_wording",
                            "question": "Which wording?"
                        }
                    },
                    {
                        "title": "Real live decision row",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_owner_decision",
                            "questionId": "hg_real_1",
                            "question": "Approve budget?"
                        }
                    },
                    {
                        "title": "Pending zombie dispatch",
                        "status": "pending",
                        "blocker": {
                            "kind": "active_dispatch",
                            "assignmentId": "asgn-zombie-1"
                        }
                    },
                    {
                        "title": "Actionable GPU wait",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "GPU 0",
                            "check": "nvidia-smi",
                            "ownerAction": "Wait for slot"
                        }
                    },
                    {
                        "title": "Owner reply mislabeled as external resource",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "Owner 选择 arming 旗标",
                            "check": "owner 在本对话的答复",
                            "ownerAction": "在本对话回答：选 `--pad fixed` 还是 `--pad-width N`"
                        }
                    },
                    {
                        "title": "Terminal limit row",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "Archived tape",
                            "check": "ls /tape",
                            "unavailable": true,
                            "limit": "offline permanently"
                        }
                    }
                ]
            },
            "evidence_rows": [
                {"taskKey": "k-dangling", "phase": "waiting"},
                {"taskKey": "k-real", "phase": "waiting"},
                {"taskKey": "k-orphan", "phase": "orphaned", "assignmentId": "asgn-zombie-1"},
                {"taskKey": "k-gpu", "phase": "waiting"},
                {"taskKey": "k-owner-reply", "phase": "waiting"},
                {"taskKey": "k-limit", "phase": "limit"}
            ],
            "open_question_ids": ["hg_real_1"],
            "page_rows": 20
        }));
        let bp = &agg["board_progress"];
        assert_eq!(bp["dangling_decision_pending"], json!(1));
        assert_eq!(bp["owner_decision_pending"], json!(1));
        assert_eq!(bp["orphaned_pending_dispatch"], json!(1));
        assert_eq!(bp["recheckable_external_wait"], json!(1));
        assert_eq!(bp["terminal_limit_pending"], json!(1));
        assert_eq!(bp["actionable_tasks"].as_array().unwrap().len(), 2);
        assert_eq!(
            bp["recheckable_external_tasks"].as_array().unwrap().len(),
            1
        );

        // Dangling decision + orphaned pending dispatch ALWAYS stall an idle lead.
        let stall = evaluate_router_stall(&json!({
            "lane": {"idle": true, "turn_id": "t-1", "status": "completed", "settled_at": 5000},
            "workers": [],
            "board": bp,
            "running_workers": 0,
            "latest_from_watchdog": false,
        }));
        assert_eq!(stall["stalled"], json!(true));
        assert_eq!(stall["needs_external_recheck"], json!(true));
        let reason = stall["stall_reason"].as_str().unwrap();
        assert!(reason.contains("1 dangling_decision pending"));
        assert!(reason.contains("1 orphaned pending dispatch"));

        // Board with ONLY an actionable external wait (no stall) sets needs_external_recheck=true
        // when idle & settled with no prior recheck, and false once rechecked since settled_at.
        let ext_only_board = json!({
            "stalled_in_progress": 0,
            "orphaned_in_progress": 0,
            "ready_to_dispatch_pending": 0,
            "dangling_decision_pending": 0,
            "orphaned_pending_dispatch": 0,
            "unverified_in_progress": 0,
            "recheckable_external_wait": 2,
            "terminal_limit_pending": 1,
        });
        let ext_verdict = evaluate_router_stall(&json!({
            "lane": {"idle": true, "turn_id": "t-2", "status": "completed", "settled_at": 5000},
            "workers": [],
            "board": ext_only_board,
            "running_workers": 0,
            "latest_from_watchdog": false,
        }));
        assert_eq!(ext_verdict["stalled"], json!(false));
        assert_eq!(ext_verdict["needs_external_recheck"], json!(true));

        let rechecked = evaluate_router_stall(&json!({
            "lane": {"idle": true, "turn_id": "t-2", "status": "completed", "settled_at": 5000},
            "workers": [],
            "board": ext_only_board,
            "running_workers": 0,
            "latest_from_watchdog": false,
            "external_rechecked_at": 5000,
        }));
        assert_eq!(rechecked["needs_external_recheck"], json!(false));

        // Terminal limits alone NEVER stall or trigger recheck.
        let limit_only = evaluate_router_stall(&json!({
            "lane": {"idle": true, "turn_id": "t-3", "status": "completed", "settled_at": 5000},
            "workers": [],
            "board": {
                "stalled_in_progress": 0,
                "orphaned_in_progress": 0,
                "ready_to_dispatch_pending": 0,
                "dangling_decision_pending": 0,
                "orphaned_pending_dispatch": 0,
                "unverified_in_progress": 0,
                "recheckable_external_wait": 0,
                "terminal_limit_pending": 6,
            },
            "running_workers": 0,
            "latest_from_watchdog": false,
        }));
        assert_eq!(limit_only["stalled"], json!(false));
        assert_eq!(limit_only["needs_external_recheck"], json!(false));

        // needs_review surfaces recheckable_external_waits when present.
        let nr = needs_review(&json!({
            "global_router": {"stalled": false},
            "projects": [{"stalled": false, "needs_external_recheck": true}],
            "open_signals": [],
            "outbox": [],
            "channels": [],
        }));
        assert_eq!(nr["counts"]["recheckable_external_waits"], json!(1));
    }

    #[test]
    fn aggregate_board_progress_promotes_terminal_dependencies_and_separates_owner_action() {
        let agg = aggregate_board_progress(&json!({
            "board": {
                "revision": 12,
                "tasks": [
                    {
                        "title": "Downstream after completed upstream",
                        "status": "pending",
                        "blocker": {
                            "kind": "blocked_by_dependency",
                            "assignmentId": "asgn-upstream-done",
                            "grantRevision": 1
                        }
                    },
                    {
                        "title": "Owner account binding step",
                        "status": "pending",
                        "blocker": {
                            "kind": "needs_external_resource",
                            "resource": "OpenReview account",
                            "check": "owner activates account",
                            "ownerAction": "owner 本人激活账号"
                        }
                    }
                ]
            },
            "evidence_rows": [
                {"taskKey": "k-dep", "phase": "waiting"},
                {"taskKey": "k-act", "phase": "waiting"}
            ],
            "dependency_phases": {
                "asgn-upstream-done": "completed"
            },
            "page_rows": 20
        }));
        let bp = &agg["board_progress"];
        assert_eq!(bp["ready_to_dispatch_pending"], json!(1), "{bp}");
        assert_eq!(bp["dependency_pending"], json!(0), "{bp}");
        assert_eq!(bp["owner_action_pending"], json!(1), "{bp}");
        assert_eq!(bp["owner_decision_pending"], json!(0), "{bp}");
        assert_eq!(bp["recheckable_external_wait"], json!(0), "{bp}");
    }
}
