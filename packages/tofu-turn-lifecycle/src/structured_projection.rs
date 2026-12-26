//! Authoritative server-side structured Turn projection enrichers.
//!
//! Replaces brittle frontend regex heuristics by computing strongly-typed
//! projection documents in Rust (both on live Turn settlement and on read-time
//! backfill for historical Turns):
//! - `projection.wakeEvent` (`TurnWakeEvent`) -> replaces `lead-signal-classification.ts`
//! - `projection.controlOutcome` (`TurnControlOutcome`) -> replaces `[END_TURN]`/`[SILENT]`/idle-wait regexes
//! - `projection._inboxInjects[].previews[].injectionPayload` (`TurnInjectionPayload`) -> replaces `<swarm-update>`/`<task-notification>` XML regex
//! - `projection.toolRounds[].editOutcomes` (`TurnToolEditOutcome[]`) -> replaces `EK_*` table & `[N] FAIL` regex

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

const EDIT_FAILURE_TOOLS: &[&str] = &[
    "edit_file",
    "multi_edit",
    "apply_patch",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
];

const KNOWN_EDIT_ERROR_KINDS: &[&str] = &[
    "ambiguous-match",
    "echo-content",
    "file-not-found",
    "invalid-edit",
    "mapping-failed",
    "match-not-found",
    "path-invalid",
    "read-failed",
    "write-failed",
];

const SWARM_REPORT_TAGS: &[&str] = &["report", "result", "summary", "content", "message"];
const MAX_EDIT_OUTCOME_ROWS: usize = 30;
const MAX_EDIT_TOOLTIP_CHARS: usize = 4000;
const MAX_XML_SCAN_CHARS: usize = 48_000;
const MAX_PREVIEW_CHARS: usize = 8000;

fn end_turn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?im)(?:^|\n)[ \t]*\[END_TURN:\s*([a-z_]+)\][ \t]*(?:\n|$)|[ \t]*\[END_TURN:\s*([a-z_]+)\][ \t]*$",
        )
        .expect("valid static regex: end_turn_re")
    })
}

fn bare_silent_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*\[SILENT\]\s*$").expect("valid static regex: bare_silent_re")
    })
}

fn legacy_idle_wait_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:No action taken(?:,\s*nothing pending)?|Nothing pending)\.?$")
            .expect("valid static regex: legacy_idle_wait_re")
    })
}

fn tech_kv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:assignment_id|conversation_id|watch_id|worker_id|worktree|conv_id|run_id|task_id)=[^\s,;)·]+",
        )
        .expect("valid static regex: tech_kv_re")
    })
}

fn markdown_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`([^`]+)`").expect("valid static regex: markdown_code_re"))
}

fn markdown_bold_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\*\*([^*]+)\*\*").expect("valid static regex: markdown_bold_re"))
}

fn known_machine_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\[(?:Worker Settlement Notice|Project report relay|Project question relay|Project message wake|Watchdog Notice|Watchdog Fault Signal|Watchdog Stalled-Lead Resume|Watchdog Scheduled Recheck|Conversation Watch Event|Restart outcome|Quiet-hours release|Commitment\b)",
        )
        .expect("valid static regex: known_machine_header_re")
    })
}

fn generic_bracket_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\[[A-Z][^\]]{2,80}\]").expect("valid static regex: generic_bracket_header_re")
    })
}

fn remaining_attr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"<remaining\s+running="(\d+)"\s+pending="(\d+)"\s*/>"#)
            .expect("valid static regex: remaining_attr_re")
    })
}

fn edit_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\[(\d+)\]\s+(OK|FAIL|SKIP)\b\s*:?\s*(.*)$")
            .expect("valid static regex: edit_head_re")
    })
}

fn edit_op_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\S+)\s+\[(replace|insert_after|insert_before)\]\s*(.*)$")
            .expect("valid static regex: edit_op_re")
    })
}

fn edit_kind_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\[([a-z][a-z0-9-]*)\]\s*:?\s*(.*)$")
            .expect("valid static regex: edit_kind_tag_re")
    })
}

fn edit_legacy_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\S+?):\s+(.*)$").expect("valid static regex: edit_legacy_path_re")
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        (text.to_owned(), false)
    } else {
        (text.chars().take(max_chars).collect(), true)
    }
}

fn clean_line(line: &str) -> String {
    let trimmed = line.trim_start_matches(['#', '>', '*', '-', ' ', '\t']);
    let without_code = markdown_code_re().replace_all(trimmed, "$1");
    let without_bold = markdown_bold_re().replace_all(&without_code, "$1");
    without_bold.trim().to_owned()
}

fn first_meaningful_line(markdown: &str, skip_header: bool) -> String {
    let mut skipped_first = false;
    for raw in markdown.lines() {
        let text = clean_line(raw);
        if text.is_empty() {
            continue;
        }
        if skip_header && !skipped_first && text.starts_with('[') && text.contains(']') {
            skipped_first = true;
            continue;
        }
        let lower = text.to_ascii_lowercase();
        if (lower.starts_with("details:")
            || lower.starts_with("payload:")
            || lower.starts_with("raw:")
            || lower.starts_with("metadata:"))
            && text
                .split_once(':')
                .map(|(_, rhs)| rhs.trim_start())
                .is_some_and(|rhs| rhs.starts_with('{') || rhs.starts_with('['))
        {
            continue;
        }
        if lower.starts_with("do not call report_to_user") {
            continue;
        }
        if lower.starts_with("inspect the assignment")
            || lower.starts_with("inspect assignment")
            || lower.starts_with("inspect the conversation")
            || lower.starts_with("inspect conversation")
            || lower.starts_with("inspect the watch")
            || lower.starts_with("inspect watch")
        {
            continue;
        }
        return text;
    }
    for raw in markdown.lines() {
        let text = clean_line(raw);
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

fn field_value(text: &str, names: &[&str]) -> String {
    for raw_line in text.lines() {
        let stripped = raw_line.trim_start();
        let stripped = stripped
            .strip_prefix("- ")
            .or_else(|| stripped.strip_prefix("* "))
            .unwrap_or(stripped)
            .trim_start();
        let stripped = stripped.strip_prefix("**").unwrap_or(stripped);
        for name in names {
            let Some(rest) = stripped.get(..name.len()) else {
                continue;
            };
            if !rest.eq_ignore_ascii_case(name) {
                continue;
            }
            let after_name = &stripped[name.len()..];
            let after_bold = after_name
                .strip_prefix("**")
                .unwrap_or(after_name)
                .trim_start();
            let Some(after_sep) = after_bold
                .strip_prefix(':')
                .or_else(|| after_bold.strip_prefix('='))
            else {
                continue;
            };
            let value = clean_line(after_sep);
            if !value.is_empty() && !value.starts_with('{') && !value.starts_with('[') {
                return value;
            }
        }
    }
    String::new()
}

fn strip_technical_kv(line: &str) -> String {
    let removed = tech_kv_re().replace_all(line, "");
    let no_empty_parens = removed.replace("()", "");
    let collapsed = no_empty_parens
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    collapsed
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '·' | '-' | ':' | ','))
        .trim()
        .to_owned()
}

fn wake_doc(
    kind: &str,
    tone: &str,
    label_key: &str,
    label_fallback: &str,
    summary: String,
) -> Value {
    let (bounded_summary, _) = truncate_chars(summary.trim(), 1000);
    let mut obj = Map::new();
    obj.insert("kind".to_owned(), json!(kind));
    obj.insert("tone".to_owned(), json!(tone));
    obj.insert("labelKey".to_owned(), json!(label_key));
    obj.insert("labelFallback".to_owned(), json!(label_fallback));
    if !bounded_summary.is_empty() {
        obj.insert("summary".to_owned(), json!(bounded_summary));
    }
    Value::Object(obj)
}

fn summarize_worker_settlement(text: &str) -> Value {
    let lower = text.to_ascii_lowercase();
    let status_raw = {
        let f = field_value(text, &["status", "outcome", "state"]).to_ascii_lowercase();
        if !f.is_empty() {
            f
        } else if lower.contains("cancelled") {
            "cancelled".to_owned()
        } else if lower.contains("failed") || lower.contains("error") {
            "failed".to_owned()
        } else if lower.contains("interrupted") {
            "interrupted".to_owned()
        } else {
            "completed".to_owned()
        }
    };
    let title = field_value(
        text,
        &[
            "title",
            "task",
            "objective",
            "work_item",
            "assignment_title",
        ],
    );
    let summary_line = field_value(text, &["summary", "result", "note", "reason"]);
    let raw_headline = if !title.is_empty() {
        title
    } else if !summary_line.is_empty() {
        summary_line
    } else {
        first_meaningful_line(text, true)
    };
    let headline = strip_technical_kv(&raw_headline);
    if status_raw.contains("fail") || status_raw.contains("error") {
        wake_doc(
            "worker_settlement",
            "danger",
            "conversation.wake.workerFailed",
            "Task failed",
            headline,
        )
    } else if status_raw.contains("cancel") {
        wake_doc(
            "worker_settlement",
            "muted",
            "conversation.wake.workerCancelled",
            "Task cancelled",
            headline,
        )
    } else if status_raw.contains("interrupt") {
        wake_doc(
            "worker_settlement",
            "warning",
            "conversation.wake.workerInterrupted",
            "Task interrupted",
            headline,
        )
    } else {
        wake_doc(
            "worker_settlement",
            "success",
            "conversation.wake.workerCompleted",
            "Task completed",
            headline,
        )
    }
}

fn summarize_project_report(text: &str) -> Value {
    let project = field_value(text, &["project", "from", "source"]);
    let title = field_value(text, &["title", "subject", "summary"]);
    let kind_raw = field_value(text, &["kind", "report_kind", "type"]).to_ascii_lowercase();
    let tone = match kind_raw.as_str() {
        "delivery" => "success",
        "decision" => "warning",
        "blocked" => "danger",
        _ => {
            let lower = text.to_ascii_lowercase();
            if lower.contains("kind=delivery") {
                "success"
            } else if lower.contains("kind=decision") {
                "warning"
            } else if lower.contains("kind=blocked") {
                "danger"
            } else {
                "info"
            }
        }
    };
    let joined = [project, title]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let headline = if joined.is_empty() {
        first_meaningful_line(text, true)
    } else {
        joined
    };
    wake_doc(
        "project_report",
        tone,
        "conversation.wake.projectReport",
        "Project report",
        strip_technical_kv(&headline),
    )
}

fn summarize_watchdog_notice(text: &str) -> Value {
    let severity = field_value(text, &["severity"]).to_ascii_lowercase();
    let lower = text.to_ascii_lowercase();
    let is_severe = matches!(severity.as_str(), "error" | "critical" | "fatal")
        || lower.contains("severity=error")
        || lower.contains("severity=critical")
        || lower.contains("severity=fatal");
    let tone = if is_severe { "danger" } else { "warning" };
    let title = field_value(
        text,
        &["title", "symptom", "issue", "summary", "target", "subject"],
    );
    let headline = if title.is_empty() {
        first_meaningful_line(text, true)
    } else {
        title
    };
    wake_doc(
        "watchdog_alert",
        tone,
        "conversation.wake.watchdogAlert",
        "Health alert",
        strip_technical_kv(&headline),
    )
}

fn summarize_watch_event(text: &str) -> Value {
    let event = field_value(text, &["event", "transition", "status"]);
    let summary = field_value(text, &["summary", "message", "note"]);
    let joined = [event, summary]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let headline = if joined.is_empty() {
        first_meaningful_line(text, true)
    } else {
        joined
    };
    wake_doc(
        "watch_event",
        "info",
        "conversation.wake.watchEvent",
        "Session update",
        strip_technical_kv(&headline),
    )
}

fn classify_known_wake_text(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("[worker settlement notice") {
        return Some(summarize_worker_settlement(trimmed));
    }
    if lower.starts_with("[project report relay") {
        return Some(summarize_project_report(trimmed));
    }
    if lower.starts_with("[project question relay") {
        let project = field_value(trimmed, &["project", "from"]);
        let question = field_value(trimmed, &["question", "title", "summary"]);
        let joined = [project, question]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let headline = if joined.is_empty() {
            first_meaningful_line(trimmed, true)
        } else {
            joined
        };
        return Some(wake_doc(
            "project_question",
            "warning",
            "conversation.wake.projectQuestion",
            "Decision sync",
            strip_technical_kv(&headline),
        ));
    }
    if lower.starts_with("[project message wake") {
        let project = field_value(trimmed, &["project", "from", "sender"]);
        let subject = field_value(trimmed, &["subject", "title", "summary"]);
        let joined = [project, subject]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let headline = if joined.is_empty() {
            first_meaningful_line(trimmed, true)
        } else {
            joined
        };
        return Some(wake_doc(
            "project_message",
            "info",
            "conversation.wake.projectMessage",
            "Project sync",
            strip_technical_kv(&headline),
        ));
    }
    if lower.starts_with("[watchdog notice") || lower.starts_with("[watchdog fault signal") {
        return Some(summarize_watchdog_notice(trimmed));
    }
    if lower.starts_with("[watchdog stalled-lead resume") {
        let summary = field_value(trimmed, &["project", "target", "summary", "reason"]);
        let headline = if summary.is_empty() {
            first_meaningful_line(trimmed, true)
        } else {
            summary
        };
        return Some(wake_doc(
            "watchdog_resume",
            "warning",
            "conversation.wake.watchdogResume",
            "Stalled resume",
            strip_technical_kv(&headline),
        ));
    }
    if lower.starts_with("[watchdog scheduled recheck")
        || lower.starts_with("scheduled watchdog review:")
    {
        let inline = if lower.starts_with("scheduled watchdog review:") {
            trimmed
                .split_once(':')
                .map(|(_, rhs)| rhs.trim_start())
                .unwrap_or(trimmed)
        } else {
            trimmed
        };
        return Some(wake_doc(
            "watchdog_check",
            "muted",
            "conversation.wake.watchdogCheck",
            "Scheduled check",
            strip_technical_kv(&first_meaningful_line(inline, true)),
        ));
    }
    if lower.starts_with("[conversation watch event") {
        return Some(summarize_watch_event(trimmed));
    }
    if lower.starts_with("[restart outcome")
        || lower.starts_with("[quiet-hours release")
        || lower.starts_with("[commitment ")
        || lower.starts_with("[commitment]")
    {
        return Some(wake_doc(
            "system_event",
            "info",
            "conversation.wake.systemEvent",
            "System notice",
            strip_technical_kv(&first_meaningful_line(trimmed, true)),
        ));
    }
    None
}

/// Authoritative Rust classifier for internal coordination wake / system-notice Turns.
pub fn classify_wake_event(turn: &Value) -> Option<Value> {
    let projection = turn.get("projection").and_then(Value::as_object)?;
    let origin = projection.get("origin").and_then(Value::as_object);
    if origin
        .and_then(|o| o.get("forwardedFrom"))
        .is_some_and(|v| !v.is_null())
    {
        return None;
    }
    let actor = turn.get("actor").and_then(Value::as_str).unwrap_or("");
    let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
    let conv_id = turn
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");

    if kind == "router_report_notice" {
        return Some(summarize_project_report(raw));
    }

    let initiator = origin
        .and_then(|o| o.get("initiator"))
        .and_then(Value::as_str)
        .unwrap_or("");

    if actor == "human" {
        if matches!(initiator, "peer" | "proactive" | "timer" | "brain") {
            let trimmed = raw.trim();
            if known_machine_header_re().is_match(trimmed)
                || trimmed
                    .to_ascii_lowercase()
                    .starts_with("scheduled watchdog review:")
            {
                return classify_known_wake_text(raw);
            }
        }
        return None;
    }

    if actor != "virtual_user" {
        return None;
    }
    if initiator == "autopilot" {
        return None;
    }
    if let Some(classified) = classify_known_wake_text(raw) {
        return Some(classified);
    }
    if initiator == "brain" {
        return Some(wake_doc(
            "machine_brief",
            "muted",
            "conversation.machineBrief.label",
            "Automatic instruction",
            first_meaningful_line(raw, false),
        ));
    }
    if matches!(initiator, "proactive" | "timer") {
        return Some(wake_doc(
            "watchdog_check",
            "muted",
            "conversation.wake.watchdogCheck",
            "Scheduled check",
            strip_technical_kv(&first_meaningful_line(raw, true)),
        ));
    }
    if matches!(initiator, "peer" | "swarm") || generic_bracket_header_re().is_match(raw.trim()) {
        return Some(wake_doc(
            "system_event",
            "muted",
            "conversation.wake.systemEvent",
            "System notice",
            strip_technical_kv(&first_meaningful_line(raw, true)),
        ));
    }
    if initiator.is_empty() && conv_id.starts_with("coordinator-") && !raw.trim().is_empty() {
        return Some(wake_doc(
            "system_event",
            "muted",
            "conversation.wake.systemEvent",
            "System notice",
            strip_technical_kv(&first_meaningful_line(raw, true)),
        ));
    }
    None
}

/// Strip `[END_TURN: ...]` and bare `[SILENT]` tokens and classify assistant
/// control outcome (`TurnControlOutcome`).
pub fn classify_control_outcome(turn: &Value) -> Option<Value> {
    if turn.get("actor").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let projection = turn.get("projection").and_then(Value::as_object)?;
    let raw_content = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let settlement = turn.get("settlement").and_then(Value::as_object);

    let mut end_turn_reason = settlement
        .and_then(|s| s.get("endTurnReason"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut stripped_any = false;
    let without_end_turn = end_turn_re()
        .replace_all(raw_content, |caps: &regex::Captures<'_>| {
            stripped_any = true;
            if let Some(reason) = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str().trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
            {
                end_turn_reason = Some(reason);
            }
            ""
        })
        .trim()
        .to_owned();

    let bare_silent = bare_silent_re().is_match(&without_end_turn);
    let cleaned = if bare_silent {
        stripped_any = true;
        String::new()
    } else {
        without_end_turn
    };

    let settlement_silent = settlement
        .and_then(|s| s.get("silent"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_silent = settlement_silent || bare_silent;

    let skipped_reason = projection
        .get("translation")
        .and_then(Value::as_object)
        .and_then(|t| t.get("skippedReason"))
        .and_then(Value::as_str);
    let conv_id = turn
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let idle_wait = skipped_reason == Some("coordinator_idle_wait")
        || (conv_id.starts_with("coordinator-")
            && !cleaned.is_empty()
            && legacy_idle_wait_re().is_match(&cleaned));

    if !is_silent && end_turn_reason.is_none() && !idle_wait && !stripped_any {
        return None;
    }

    let mut out = Map::new();
    out.insert("silent".to_owned(), Value::Bool(is_silent));
    if let Some(reason) = end_turn_reason {
        let (bounded, _) = truncate_chars(&reason, 64);
        out.insert("endTurnReason".to_owned(), Value::String(bounded));
    }
    if idle_wait {
        out.insert("idleWait".to_owned(), Value::Bool(true));
    }
    if stripped_any && cleaned != raw_content {
        out.insert("displayContent".to_owned(), Value::String(cleaned));
    }
    Some(Value::Object(out))
}

fn unescape_minimal_xml(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn pick_xml_tag(raw: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = raw.find(&open)? + open.len();
    let end = raw[start..].find(&close)?;
    let inner = unescape_minimal_xml(&raw[start..start + end]);
    let trimmed = inner.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Parse `<swarm-update>` or `<task-notification>` XML payload from an
/// injection preview into a strongly-typed `TurnInjectionPayload`.
pub fn extract_injection_payload(preview: &Value) -> Option<Value> {
    let source = preview.get("text").and_then(Value::as_str)?;
    let (raw_slice, was_sliced) = truncate_chars(source, MAX_XML_SCAN_CHARS);
    let kind = if raw_slice.contains("<swarm-update>") {
        "swarm_update"
    } else if raw_slice.contains("<task-notification>") {
        "task_notification"
    } else {
        return None;
    };

    let mut out = Map::new();
    out.insert("kind".to_owned(), Value::String(kind.to_owned()));

    let fallback_agent = preview
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(agent_id) = pick_xml_tag(&raw_slice, "agent-id").or(fallback_agent) {
        let (bounded, _) = truncate_chars(&agent_id, 160);
        out.insert("agentId".to_owned(), Value::String(bounded));
    }
    if let Some(role) = pick_xml_tag(&raw_slice, "role") {
        let (bounded, _) = truncate_chars(&role, 80);
        out.insert("role".to_owned(), Value::String(bounded));
    }
    if let Some(status) = pick_xml_tag(&raw_slice, "status") {
        let (bounded, _) = truncate_chars(&status, 64);
        out.insert("status".to_owned(), Value::String(bounded));
    }
    if let Some(elapsed) = pick_xml_tag(&raw_slice, "elapsed-seconds") {
        let (bounded, _) = truncate_chars(&elapsed, 64);
        out.insert("elapsed".to_owned(), Value::String(bounded));
    }
    if let Some(tokens) = pick_xml_tag(&raw_slice, "tokens") {
        let (bounded, _) = truncate_chars(&tokens, 64);
        out.insert("tokens".to_owned(), Value::String(bounded));
    }
    if let Some(output_file) = pick_xml_tag(&raw_slice, "output-file") {
        let (bounded, _) = truncate_chars(&output_file, 512);
        out.insert("outputFile".to_owned(), Value::String(bounded));
    }
    if let Some(error) = pick_xml_tag(&raw_slice, "error") {
        let (bounded, _) = truncate_chars(&error, 2000);
        out.insert("error".to_owned(), Value::String(bounded));
    }

    let report_tag = SWARM_REPORT_TAGS
        .iter()
        .copied()
        .find(|tag| raw_slice.contains(&format!("<{tag}>")))
        .unwrap_or(SWARM_REPORT_TAGS[0]);
    if let Some(complete) = pick_xml_tag(&raw_slice, report_tag) {
        let (bounded, truncated) = truncate_chars(&complete, MAX_PREVIEW_CHARS);
        out.insert("preview".to_owned(), Value::String(bounded));
        if truncated {
            out.insert("previewTruncated".to_owned(), Value::Bool(true));
        }
    } else if was_sliced {
        let open = format!("<{report_tag}>");
        if let Some(pos) = raw_slice.find(&open) {
            let prefix = unescape_minimal_xml(&raw_slice[pos + open.len()..]);
            let trimmed = prefix.trim();
            if !trimmed.is_empty() {
                let (bounded, _) = truncate_chars(trimmed, MAX_PREVIEW_CHARS);
                out.insert("preview".to_owned(), Value::String(bounded));
                out.insert("previewTruncated".to_owned(), Value::Bool(true));
            }
        }
    }

    if let Some(caps) = remaining_attr_re().captures(&raw_slice) {
        if let (Some(running), Some(pending)) = (
            caps.get(1).and_then(|m| m.as_str().parse::<u64>().ok()),
            caps.get(2).and_then(|m| m.as_str().parse::<u64>().ok()),
        ) {
            out.insert("running".to_owned(), json!(running));
            out.insert("pending".to_owned(), json!(pending));
        }
    }

    Some(Value::Object(out))
}

fn known_edit_error_kind(kind: &str) -> &str {
    if KNOWN_EDIT_ERROR_KINDS.binary_search(&kind).is_ok() {
        kind
    } else {
        ""
    }
}

fn split_edit_error_kind(rest: &str) -> (&str, String) {
    if let Some(caps) = edit_kind_tag_re().captures(rest) {
        let candidate = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let known = known_edit_error_kind(candidate);
        if !known.is_empty() {
            let msg = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");
            return (known, msg.to_owned());
        }
    }
    ("", rest.trim().to_owned())
}

fn parse_edit_outcome_body(body: &str) -> (String, String, String, String) {
    if body.starts_with('[') {
        let (kind, message) = split_edit_error_kind(body);
        if !kind.is_empty() {
            return (String::new(), String::new(), kind.to_owned(), message);
        }
    }
    if let Some(caps) = edit_op_re().captures(body) {
        let path = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_owned();
        let operation = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_owned();
        let rest = caps.get(3).map(|m| m.as_str()).unwrap_or("");
        let (kind, message) = split_edit_error_kind(rest);
        return (path, operation, kind.to_owned(), message);
    }
    if let Some(caps) = edit_legacy_path_re().captures(body) {
        let candidate_path = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if candidate_path.contains(['.', '/', '\\']) {
            let message = caps
                .get(2)
                .map(|m| m.as_str().trim())
                .unwrap_or("")
                .to_owned();
            return (
                candidate_path.to_owned(),
                String::new(),
                String::new(),
                message,
            );
        }
    }
    (
        String::new(),
        String::new(),
        String::new(),
        body.trim().to_owned(),
    )
}

fn unwrap_edit_result_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || trimmed.len() > 200_000 {
        return raw.to_owned();
    }
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if (matches!(status, "error" | "partial") || obj.get("contractVersion").is_some())
            && obj.get("summary").and_then(Value::as_str).is_some()
        {
            return obj["summary"].as_str().unwrap_or(raw).to_owned();
        }
    }
    raw.to_owned()
}

/// Extract structured `TurnToolEditOutcome[]` for settled edit tool rounds.
pub fn parse_edit_outcomes_for_round(round: &Value) -> Option<Vec<Value>> {
    let tool_name = round.get("toolName").and_then(Value::as_str)?;
    if !EDIT_FAILURE_TOOLS.contains(&tool_name) {
        return None;
    }
    let raw_content = round
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("content"))
        .and_then(Value::as_str)
        .or_else(|| round.get("toolContent").and_then(Value::as_str))?;
    let unwrapped = unwrap_edit_result_text(raw_content);
    let mut entries: Vec<(u64, bool, String, String, String, String, String)> = Vec::new();
    for line in unwrapped.lines() {
        if let Some(caps) = edit_head_re().captures(line) {
            let index = caps
                .get(1)
                .and_then(|m| m.as_str().parse::<u64>().ok())
                .unwrap_or(0);
            let ok = caps.get(2).map(|m| m.as_str()) == Some("OK");
            let rest = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let (path, operation, kind, message) = parse_edit_outcome_body(rest);
            entries.push((index, ok, path, operation, kind, message, rest.to_owned()));
        } else if let Some(last) = entries.last_mut() {
            last.5.push('\n');
            last.5.push_str(line);
            last.6.push('\n');
            last.6.push_str(line);
        }
    }
    if entries.is_empty() {
        // Also recognize single-file native `Error editing <path> [<kind>]: <msg>` lines.
        let trimmed = unwrapped.trim();
        if let Some(rest) = trimmed.strip_prefix("Error editing ") {
            if let Some((path_and_kind, msg)) = rest.split_once(": ") {
                let mut parts = path_and_kind.splitn(2, " [");
                let path = parts.next().unwrap_or("").trim().to_owned();
                let kind = parts
                    .next()
                    .and_then(|s| s.strip_suffix(']'))
                    .map(known_edit_error_kind)
                    .unwrap_or("")
                    .to_owned();
                if !kind.is_empty() {
                    entries.push((
                        0,
                        false,
                        path,
                        "replace".to_owned(),
                        kind,
                        msg.to_owned(),
                        rest.to_owned(),
                    ));
                }
            }
        }
    }
    if entries.is_empty() {
        return None;
    }
    let out = entries
        .into_iter()
        .take(MAX_EDIT_OUTCOME_ROWS)
        .map(|(index, ok, path, operation, kind, message, body)| {
            let msg_trimmed = message.trim_end();
            let (msg_bounded, msg_trunc) = truncate_chars(msg_trimmed, MAX_EDIT_TOOLTIP_CHARS);
            let msg_final = if msg_trunc {
                format!("{msg_bounded}…")
            } else {
                msg_bounded
            };
            let (body_bounded, _) = truncate_chars(body.trim_end(), MAX_EDIT_TOOLTIP_CHARS);
            let mut obj = Map::new();
            obj.insert("index".to_owned(), json!(index));
            obj.insert("ok".to_owned(), Value::Bool(ok));
            obj.insert("path".to_owned(), Value::String(path));
            obj.insert("operation".to_owned(), Value::String(operation));
            obj.insert("kind".to_owned(), Value::String(kind));
            obj.insert("message".to_owned(), Value::String(msg_final));
            obj.insert("body".to_owned(), Value::String(body_bounded));
            Value::Object(obj)
        })
        .collect();
    Some(out)
}

/// Idempotently enrich a Turn record's `projection` with authoritative
/// server-computed `wakeEvent`, `controlOutcome`, `injectionPayload`, and
/// `editOutcomes` fields. Safe for both live settlement and read-time backfill.
pub fn enrich_turn_projection(turn: &mut Value) {
    let wake_event = {
        let has_wake = turn
            .get("projection")
            .and_then(|p| p.get("wakeEvent"))
            .is_some_and(Value::is_object);
        if has_wake {
            None
        } else {
            classify_wake_event(turn)
        }
    };
    let control_outcome = classify_control_outcome(turn);

    let Some(projection) = turn.get_mut("projection").and_then(Value::as_object_mut) else {
        return;
    };

    if let Some(wake) = wake_event {
        projection.insert("wakeEvent".to_owned(), wake);
    }
    if let Some(Value::Object(classified)) = control_outcome {
        match projection.get_mut("controlOutcome") {
            Some(Value::Object(existing)) => {
                // Merge missing fields (such as `idleWait`, `displayContent`, or
                // `endTurnReason`) into partial `controlOutcome` objects persisted
                // by upstream writers without clobbering existing fields.
                for (key, value) in classified {
                    let missing_or_null_idle = !existing.contains_key(&key)
                        || (key == "idleWait"
                            && value == Value::Bool(true)
                            && existing.get("idleWait").is_none_or(Value::is_null));
                    if missing_or_null_idle {
                        existing.insert(key, value);
                    }
                }
            }
            _ => {
                projection.insert("controlOutcome".to_owned(), Value::Object(classified));
            }
        }
    }

    // Populate structured `injectionPayload` on `_inboxInjects[].previews[]`.
    if let Some(Value::Array(injects)) = projection.get_mut("_inboxInjects") {
        for inject in injects.iter_mut() {
            if let Some(Value::Array(previews)) = inject
                .as_object_mut()
                .and_then(|obj| obj.get_mut("previews"))
            {
                for preview in previews.iter_mut() {
                    let already_has = preview
                        .get("injectionPayload")
                        .is_some_and(Value::is_object);
                    if !already_has {
                        if let Some(payload) = extract_injection_payload(preview) {
                            if let Some(obj) = preview.as_object_mut() {
                                obj.insert("injectionPayload".to_owned(), payload);
                            }
                        }
                    }
                }
            }
        }
    }

    // Populate structured `editOutcomes[]` on `toolRounds[]` and mirror onto `segments[]._round`.
    let mut outcomes_by_call_id: std::collections::HashMap<String, Value> =
        std::collections::HashMap::new();
    if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
        for round in rounds.iter_mut() {
            let already_has = round
                .get("editOutcomes")
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
            if !already_has {
                if let Some(outcomes) = parse_edit_outcomes_for_round(round) {
                    let val = Value::Array(outcomes);
                    if let Some(call_id) = round
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        outcomes_by_call_id.insert(call_id.to_owned(), val.clone());
                    }
                    if let Some(obj) = round.as_object_mut() {
                        obj.insert("editOutcomes".to_owned(), val);
                    }
                }
            } else if let (Some(call_id), Some(existing)) = (
                round
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                round.get("editOutcomes"),
            ) {
                outcomes_by_call_id.insert(call_id.to_owned(), existing.clone());
            }
        }
    }
    if !outcomes_by_call_id.is_empty() {
        if let Some(Value::Array(segments)) = projection.get_mut("segments") {
            for seg in segments.iter_mut() {
                let Some(seg_obj) = seg.as_object_mut() else {
                    continue;
                };
                if seg_obj.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let call_id = seg_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if let Some(outcomes) = outcomes_by_call_id.get(&call_id) {
                    if let Some(round_obj) =
                        seg_obj.get_mut("_round").and_then(Value::as_object_mut)
                    {
                        round_obj
                            .entry("editOutcomes".to_owned())
                            .or_insert_with(|| outcomes.clone());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_edit_error_kinds_is_sorted_for_binary_search() {
        for pair in KNOWN_EDIT_ERROR_KINDS.windows(2) {
            assert!(pair[0] < pair[1], "{:?} >= {:?}", pair[0], pair[1]);
        }
    }

    #[test]
    fn classifies_worker_settlement_wake_event() {
        let mut turn = json!({
            "actor": "virtual_user",
            "kind": "input",
            "conversationId": "coordinator-1",
            "projection": {
                "origin": { "blockId": "origin", "initiator": "peer" },
                "content": "[Worker Settlement Notice]\nstatus: failed\ntitle: Build release artifact assignment_id=a123\n"
            }
        });
        enrich_turn_projection(&mut turn);
        let wake = &turn["projection"]["wakeEvent"];
        assert_eq!(wake["kind"], "worker_settlement");
        assert_eq!(wake["tone"], "danger");
        assert_eq!(wake["labelKey"], "conversation.wake.workerFailed");
        assert_eq!(wake["summary"], "Build release artifact");
    }

    #[test]
    fn classifies_control_outcome_and_strips_markers() {
        let mut turn = json!({
            "actor": "assistant",
            "kind": "reply",
            "conversationId": "coordinator-1",
            "projection": {
                "content": "All workers healthy.\n[END_TURN: awaiting_human]"
            },
            "settlement": {}
        });
        enrich_turn_projection(&mut turn);
        let ctrl = &turn["projection"]["controlOutcome"];
        assert_eq!(ctrl["silent"], false);
        assert_eq!(ctrl["endTurnReason"], "awaiting_human");
        assert_eq!(ctrl["displayContent"], "All workers healthy.");
    }

    #[test]
    fn extracts_swarm_update_xml_into_structured_injection_payload() {
        let mut turn = json!({
            "actor": "assistant",
            "kind": "reply",
            "projection": {
                "_inboxInjects": [{
                    "blockId": "injection:inbox:round-1",
                    "previews": [{
                        "agentId": "fallback",
                        "text": "<swarm-update><agent-id>coder-1</agent-id><role>coder</role><status>completed</status><elapsed-seconds>12</elapsed-seconds><tokens>450</tokens><report>Fixed &lt;div&gt; layout</report><remaining running=\"1\" pending=\"2\" /></swarm-update>"
                    }]
                }]
            }
        });
        enrich_turn_projection(&mut turn);
        let payload = &turn["projection"]["_inboxInjects"][0]["previews"][0]["injectionPayload"];
        assert_eq!(payload["kind"], "swarm_update");
        assert_eq!(payload["agentId"], "coder-1");
        assert_eq!(payload["role"], "coder");
        assert_eq!(payload["status"], "completed");
        assert_eq!(payload["elapsed"], "12");
        assert_eq!(payload["tokens"], "450");
        assert_eq!(payload["preview"], "Fixed <div> layout");
        assert_eq!(payload["running"], 1);
        assert_eq!(payload["pending"], 2);
    }

    #[test]
    fn parses_batch_edit_outcomes_with_closed_error_kind_taxonomy() {
        let mut turn = json!({
            "actor": "assistant",
            "kind": "reply",
            "projection": {
                "toolRounds": [{
                    "toolCallId": "call_1",
                    "toolName": "edit_file",
                    "result": {
                        "status": "error",
                        "content": "{\"status\":\"error\",\"summary\":\"[0] OK: src/a.rs [replace] applied\\n[1] FAIL: src/b.rs [replace] [match-not-found]: anchor absent\\n  hint line\"}"
                    }
                }],
                "segments": [{
                    "type": "tool_use",
                    "id": "call_1",
                    "blockId": "tool:call_1",
                    "name": "edit_file",
                    "_round": { "toolCallId": "call_1", "toolName": "edit_file" },
                    "result": { "status": "error" }
                }]
            }
        });
        enrich_turn_projection(&mut turn);
        let outcomes = turn["projection"]["toolRounds"][0]["editOutcomes"]
            .as_array()
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["ok"], true);
        assert_eq!(outcomes[0]["path"], "src/a.rs");
        assert_eq!(outcomes[1]["ok"], false);
        assert_eq!(outcomes[1]["kind"], "match-not-found");
        assert!(outcomes[1]["message"]
            .as_str()
            .unwrap()
            .contains("hint line"));
        assert_eq!(
            turn["projection"]["segments"][0]["_round"]["editOutcomes"][1]["kind"],
            "match-not-found"
        );
    }
}
