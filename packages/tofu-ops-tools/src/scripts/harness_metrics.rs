#![forbid(unsafe_code)]
//! Pure-Rust engine for `scripts/harness_metrics.py`.

use crate::error::{RpcError, RpcResult};
use chrono::{Local, NaiveDateTime, TimeZone};
use fancy_regex::Regex as FancyRegex;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;
use url::{Host, Url};

const ROLE_GLOBAL_ROUTER: &str = "global_router";
const ROLE_PROJECT_ROUTER: &str = "project_router";
const ROLE_WATCHDOG: &str = "watchdog";
const ROLE_WORKER: &str = "worker";
const ROUTER_ROLES: &[&str] = &[ROLE_GLOBAL_ROUTER, ROLE_PROJECT_ROUTER, ROLE_WATCHDOG];
const HARNESS_ROLES: &[&str] = &[
    ROLE_GLOBAL_ROUTER,
    ROLE_PROJECT_ROUTER,
    ROLE_WATCHDOG,
    ROLE_WORKER,
];
const MODEL_TURN_KINDS: &[&str] = &["reply", "scheduled_reply", "channel_reply"];
const TOOLS_WITH_ARGUMENTS: &[&str] = &[
    "delegate_project_work",
    "report_to_user",
    "watchdog_resolve_signals",
    "ask_human",
];
const WORKER_STATUS_TOOLS: &[&str] = &["poll", "await_project_workers", "get_project_workers"];
const SETTLED: &[&str] = &["completed", "failed", "interrupted"];
const INTERVENTION_CLASSES: &[&str] = &["recover", "approve", "correct", "repeat"];

const RECOVER_CUES: &[&str] = &[
    "挂了",
    "挂掉",
    "卡住",
    "卡了",
    "卡死",
    "停摆",
    "停了",
    "停工",
    "没反应",
    "不动了",
    "崩了",
    "崩溃",
    "宕机",
    "压垮",
    "恢复",
    "修复",
    "修一下",
    "重启",
    "报错",
    "出错",
    "失败",
    "断了",
    "掉线",
    "没回复",
    "怎么还没",
    "还没好",
    "继续",
    "continue",
    "retry",
    "stuck",
    "crash",
    "crashed",
    "broken",
    "not responding",
    "restart",
    "recover",
];
const APPROVE_CUES: &[&str] = &[
    "你决定",
    "你定",
    "全权",
    "无所谓",
    "都可以",
    "就这样",
    "我已经(?!说)",
    "已经被我",
];
const CORRECT_CUES: &[&str] = &[
    "(?<!对)不对",
    "(?<!是)不是",
    "错了",
    "搞错",
    "(?<!要)不要",
    "别再",
    "别用",
    "别做",
    "别管",
    "你别",
    "(?<!行)不行",
    "(?<!用)不用",
    "不需要",
    "不必",
    "没必要",
    "重新",
    "重做",
    "改成",
    "改为",
    "改一下",
    "换成",
    "为什么",
    "怎么又",
    "(?<!够)不够",
    "太少",
    "太多",
    "跑偏",
    "没有按",
    "没按",
    "没看到",
    "没有看到",
    "更详细",
    "认真",
    "其实",
    "明明",
    "放弃",
    "算了",
    "你不能",
    "^那你",
    "wrong",
    "instead",
    "don't",
    "do not",
    "should",
    "why",
    "redo",
];
const REPEAT_CUES: &[&str] = &[
    "我说过",
    "说过了",
    "再说一遍",
    "之前说",
    "刚才说",
    "我已经说",
    "重复说",
    "还是没",
    "还是不",
    "到底",
    "了没有",
    "完没有",
    "太慢",
    "快点",
    "加速",
    "抓紧",
    "全力推进",
    "未尽",
    "again",
    "already told",
    "as i said",
];
const APPROVE_WORDS: &[&str] = &[
    "开",
    "关",
    "行",
    "好",
    "嗯",
    "对",
    "是",
    "删",
    "可",
    "可以",
    "同意",
    "批准",
    "确认",
    "好的",
    "好吧",
    "没问题",
    "删除",
    "删掉",
    "是的",
    "对的",
    "去做",
    "开始",
    "做吧",
    "开吧",
    "发吧",
    "ok",
    "okay",
    "y",
    "yes",
    "sure",
    "lgtm",
    "approve",
    "agree",
];

const SHORT_REPLY_CHARS: usize = 20;
const OPTION_REPLY_CHARS: usize = 2;
const REPEAT_SIMILARITY: f64 = 0.8;

fn api_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("APIError", msg)
}

fn owner_action_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(continue|regenerate|checkpoint_resume|answer_guidance):[0-9a-f-]{36}:\d+$")
            .expect("valid regex")
    })
}

fn failed_births_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"Delegations ((?:[0-9a-f-]{36}(?:, )?)+) could not start a Worker")
            .expect("valid regex")
    })
}

fn assignment_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
            .expect("valid regex")
    })
}

fn signal_notice_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"Signal: ([0-9a-f]{32}) \(source=([a-z_]+), opened (\d{4}-\d\d-\d\d \d\d:\d\d:\d\d) UTC\)")
            .expect("valid regex")
    })
}

fn signal_record_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#""resolvedAt":\s*(\d{13}),\s*"signalId":\s*"([0-9a-f]{32})",\s*"source":\s*"([a-z_]+)""#)
            .expect("valid regex")
    })
}

fn signal_created_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""createdAt":\s*(\d{13})"#).expect("valid regex"))
}

fn open_signal_count_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"open signals=(\d+)").expect("valid regex"))
}

fn sentence_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[。！？!?\n]|\.\s").expect("valid regex"))
}

fn clause_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[，,；;：:、。！？!?\n]").expect("valid regex"))
}

fn compile_cue_pattern(cues: &[&str]) -> FancyRegex {
    let mut parts = Vec::with_capacity(cues.len());
    for &cue in cues {
        if cue.starts_with("(?") || cue.starts_with('^') || cue.ends_with(')') {
            parts.push(cue.to_string());
        } else if cue.is_ascii() {
            parts.push(format!(r"\b{}\b", regex::escape(cue)));
        } else {
            parts.push(regex::escape(cue));
        }
    }
    FancyRegex::new(&format!("(?i){}", parts.join("|"))).expect("valid cue fancy_regex")
}

fn recover_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| compile_cue_pattern(RECOVER_CUES))
}

fn approve_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| compile_cue_pattern(APPROVE_CUES))
}

fn correct_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| compile_cue_pattern(CORRECT_CUES))
}

fn repeat_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| compile_cue_pattern(REPEAT_CUES))
}

fn approve_words_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| APPROVE_WORDS.iter().copied().collect())
}

fn approve_prefixes() -> &'static Vec<&'static str> {
    static PREF: OnceLock<Vec<&'static str>> = OnceLock::new();
    PREF.get_or_init(|| {
        let mut v: Vec<&'static str> = APPROVE_WORDS
            .iter()
            .copied()
            .filter(|w| w.chars().count() > 1)
            .collect();
        v.sort_unstable();
        v
    })
}

// ── URL validation & time helpers ────────────────────────────────────────────

fn validate_loopback_origin(origin: &str) -> RpcResult<Value> {
    let parsed = Url::parse(origin)
        .map_err(|_| api_err("--api-url must be an http loopback IP origin without a path"))?;
    let host_ip = match parsed.host() {
        Some(Host::Ipv4(v4)) if v4.is_loopback() => Some(v4.to_string()),
        Some(Host::Ipv6(v6)) if v6.is_loopback() => Some(v6.to_string()),
        _ => None,
    };
    let path_ok = parsed.path().is_empty() || parsed.path() == "/";
    let query_ok = parsed.query().is_none() && !origin.contains('?');
    if parsed.scheme() != "http" || host_ip.is_none() || !path_ok || !query_ok {
        return Err(api_err(
            "--api-url must be an http loopback IP origin without a path",
        ));
    }
    Ok(json!({
        "host": host_ip.unwrap(),
        "port": parsed.port().unwrap_or(80),
    }))
}

fn local_dt_from_ms(ms: i64) -> chrono::DateTime<Local> {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) * 1_000_000) as u32;
    Local
        .timestamp_opt(secs, nanos)
        .earliest()
        .unwrap_or_else(|| Local.timestamp_opt(0, 0).earliest().unwrap())
}

fn local_day(ms: i64) -> String {
    local_dt_from_ms(ms).format("%Y-%m-%d").to_string()
}

fn local_iso(ms: i64) -> String {
    let dt = local_dt_from_ms(ms);
    if dt.timestamp_subsec_nanos() == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

fn window_days(start_ms: i64, end_ms: i64) -> Vec<String> {
    let mut day = local_dt_from_ms(start_ms).date_naive();
    let last = local_dt_from_ms(end_ms - 1).date_naive();
    let mut days = Vec::new();
    while day <= last {
        days.push(day.format("%Y-%m-%d").to_string());
        let Some(next) = day.succ_opt() else {
            break;
        };
        day = next;
    }
    days
}

fn percentile(values: &[f64], fraction: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut ordered = values.to_vec();
    ordered.sort_by(|a, b| a.total_cmp(b));
    let idx = ((fraction * ordered.len() as f64).ceil() as isize - 1).max(0) as usize;
    ordered.get(idx.min(ordered.len() - 1)).copied()
}

fn ratio(numerator: f64, denominator: f64) -> Option<f64> {
    if denominator != 0.0 {
        Some(numerator / denominator)
    } else {
        None
    }
}

fn round2(val: f64) -> f64 {
    let r = (val * 100.0).round() / 100.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn val_as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

fn val_as_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

fn val_as_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

// ── Slimming & collection helpers ────────────────────────────────────────────

fn parse_json_obj(text: &str) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn projection_text(projection: &Value) -> String {
    if let Some(orig) = projection.get("originalContent").and_then(Value::as_str) {
        if !orig.trim().is_empty() {
            return orig.to_string();
        }
    }
    let mut parts = Vec::new();
    if let Some(segs) = projection.get("segments").and_then(Value::as_array) {
        for seg in segs {
            if seg.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = seg.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
        }
    }
    if !parts.is_empty() {
        return parts.join("\n");
    }
    val_as_str_or_empty(projection.get("content"))
}

fn resolved_records(content: &str) -> Vec<Value> {
    if let Some(obj) = parse_json_obj(content) {
        if let Some(arr) = obj.get("resolved").and_then(Value::as_array) {
            return arr
                .iter()
                .filter(|item| item.is_object())
                .map(|item| {
                    json!({
                        "signalId": item.get("signalId").cloned().unwrap_or(Value::Null),
                        "source": item.get("source").cloned().unwrap_or(Value::Null),
                        "createdAt": item.get("createdAt").cloned().unwrap_or(Value::Null),
                        "resolvedAt": item.get("resolvedAt").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
        }
    }
    let mut records = Vec::new();
    let mut floor = 0usize;
    let rec_re = signal_record_re();
    let created_re = signal_created_re();
    for cap in rec_re.captures_iter(content) {
        let Some(full) = cap.get(0) else {
            continue;
        };
        let resolved_at = cap[1].parse::<i64>().ok();
        let signal_id = &cap[2];
        let source = &cap[3];
        let slice = &content[floor..full.start()];
        let created_at = created_re
            .captures_iter(slice)
            .last()
            .and_then(|c| c[1].parse::<i64>().ok());
        records.push(json!({
            "signalId": signal_id,
            "source": source,
            "resolvedAt": resolved_at,
            "createdAt": created_at,
        }));
        floor = full.end();
    }
    records
}

fn slim_tool(round: &Value) -> Value {
    let evidence = round.get("toolResultEvidence").unwrap_or(&Value::Null);
    let name = round
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut tool = Map::new();
    tool.insert("name".into(), Value::String(name.clone()));
    tool.insert(
        "attention".into(),
        Value::String(
            round
                .get("attentionKind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    tool.insert(
        "status".into(),
        Value::String(
            round
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    tool.insert(
        "exec".into(),
        Value::String(
            evidence
                .get("executionStatus")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    tool.insert(
        "start".into(),
        round.get("tStart").cloned().unwrap_or(Value::Null),
    );
    tool.insert(
        "end".into(),
        round.get("tEnd").cloned().unwrap_or(Value::Null),
    );

    let content = round
        .get("toolContent")
        .and_then(Value::as_str)
        .unwrap_or("");
    if WORKER_STATUS_TOOLS.contains(&name.as_str()) {
        let mut refused = BTreeSet::new();
        for cap in failed_births_re().captures_iter(content) {
            if let Some(m) = cap.get(1) {
                for id_m in assignment_id_re().find_iter(m.as_str()) {
                    refused.insert(id_m.as_str().to_string());
                }
            }
        }
        if !refused.is_empty() {
            tool.insert(
                "result".into(),
                json!({"failedToStart": refused.into_iter().collect::<Vec<_>>()}),
            );
        }
    }

    if !TOOLS_WITH_ARGUMENTS.contains(&name.as_str()) {
        return Value::Object(tool);
    }

    let arguments = round
        .get("toolArgs")
        .and_then(Value::as_str)
        .and_then(parse_json_obj)
        .unwrap_or_default();

    if name == "delegate_project_work" {
        let title = truncate_chars(&val_as_str_or_empty(arguments.get("title")), 160);
        let key = truncate_chars(&val_as_str_or_empty(arguments.get("idempotency_key")), 160);
        tool.insert("args".into(), json!({"title": title, "key": key}));
        let parsed_res = parse_json_obj(content).unwrap_or_default();
        if parsed_res.is_empty() {
            tool.insert(
                "result".into(),
                json!({"unparsed": truncate_chars(content, 300)}),
            );
        } else {
            let mut picked = Map::new();
            for field in [
                "assignment_id",
                "conversation_id",
                "status",
                "dispatch",
                "error",
            ] {
                if let Some(val) = parsed_res.get(field) {
                    picked.insert(field.into(), val.clone());
                }
            }
            tool.insert("result".into(), Value::Object(picked));
        }
    } else if name == "report_to_user" {
        let kind = match arguments.get("kind") {
            Some(v) if is_truthy(Some(v)) => v.clone(),
            _ => Value::String(String::new()),
        };
        tool.insert("args".into(), json!({"kind": kind}));
    } else if name == "watchdog_resolve_signals" {
        let ids: Vec<String> = arguments
            .get("signal_ids")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().map(|v| val_as_str_or_empty(Some(v))).collect())
            .unwrap_or_default();
        tool.insert("args".into(), json!({"signal_ids": ids}));
        tool.insert(
            "result".into(),
            json!({"records": resolved_records(content)}),
        );
    }

    Value::Object(tool)
}

fn slim_turn(conversation_id: &str, turn: &Value) -> Value {
    let projection = turn.get("projection").unwrap_or(&Value::Null);
    let origin = projection.get("origin").unwrap_or(&Value::Null);
    let settlement = turn.get("settlement").unwrap_or(&Value::Null);
    let err_obj = settlement.get("error").filter(|v| v.is_object());
    let actor = turn
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let lane = match turn.get("laneId").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "main".to_string(),
    };
    let channel = origin
        .get("channel")
        .and_then(Value::as_object)
        .and_then(|c| c.get("channel"))
        .cloned()
        .unwrap_or(Value::Null);

    let mut slim = Map::new();
    slim.insert("conv".into(), Value::String(conversation_id.to_string()));
    slim.insert(
        "turn".into(),
        turn.get("turnId").cloned().unwrap_or(Value::Null),
    );
    slim.insert(
        "ordinal".into(),
        turn.get("ordinal").cloned().unwrap_or(Value::Null),
    );
    slim.insert("lane".into(), Value::String(lane));
    slim.insert(
        "kind".into(),
        Value::String(
            turn.get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    slim.insert("actor".into(), Value::String(actor.clone()));
    slim.insert(
        "status".into(),
        Value::String(
            turn.get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    slim.insert(
        "cause".into(),
        Value::String(
            settlement
                .get("cause")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    slim.insert(
        "error".into(),
        Value::String(
            err_obj
                .and_then(|e| e.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    slim.insert(
        "created".into(),
        turn.get("createdAt").cloned().unwrap_or(Value::Null),
    );
    slim.insert(
        "updated".into(),
        turn.get("updatedAt").cloned().unwrap_or(Value::Null),
    );
    slim.insert(
        "parent".into(),
        turn.get("parentTurnId").cloned().unwrap_or(Value::Null),
    );
    slim.insert(
        "attempt".into(),
        turn.get("currentAttemptId").cloned().unwrap_or(Value::Null),
    );
    slim.insert(
        "presentation".into(),
        Value::String(
            turn.get("presentationId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    slim.insert(
        "initiator".into(),
        origin.get("initiator").cloned().unwrap_or(Value::Null),
    );
    slim.insert(
        "forwarded".into(),
        Value::Bool(is_truthy(origin.get("forwardedFrom"))),
    );
    slim.insert("channel".into(), channel);

    if actor == "human" {
        slim.insert("text".into(), Value::String(projection_text(projection)));
    }
    if let Some(cost_val) = projection
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|c| c.get("costUsd"))
        .and_then(Value::as_f64)
    {
        slim.insert("costUsd".into(), json!(cost_val));
    }
    if let Some(rounds) = projection.get("toolRounds").and_then(Value::as_array) {
        let tools: Vec<Value> = rounds
            .iter()
            .filter(|r| r.is_object())
            .map(slim_tool)
            .collect();
        if !tools.is_empty() {
            slim.insert("tools".into(), Value::Array(tools));
        }
    }
    Value::Object(slim)
}

fn slim_attempt(attempt: &Value) -> Value {
    json!({
        "attempt": attempt.get("attemptId").cloned().unwrap_or(Value::Null),
        "turn": attempt.get("turnId").cloned().unwrap_or(Value::Null),
        "operation": attempt.get("operation").and_then(Value::as_str).unwrap_or(""),
        "status": attempt.get("status").and_then(Value::as_str).unwrap_or(""),
        "command": truncate_chars(&val_as_str_or_empty(attempt.get("commandId")), 160),
        "created": attempt.get("createdAt").cloned().unwrap_or(Value::Null),
        "started": attempt.get("startedAt").cloned().unwrap_or(Value::Null),
        "settled": attempt.get("settledAt").cloned().unwrap_or(Value::Null),
    })
}

fn slim_assignment(row: &Value) -> Value {
    let request = row.get("request").unwrap_or(&Value::Null);
    let execution = row.get("execution").unwrap_or(&Value::Null);
    let delivery = row.get("delivery").unwrap_or(&Value::Null);
    let publication = row.get("publication").unwrap_or(&Value::Null);
    let review = row.get("review").unwrap_or(&Value::Null);
    json!({
        "assignment": row.get("assignmentId").cloned().unwrap_or(Value::Null),
        "worker": request.get("recipientId").cloned().unwrap_or(Value::Null),
        "coordinator": request.get("coordinatorId").cloned().unwrap_or(Value::Null),
        "project": request.get("projectPath").cloned().unwrap_or(Value::Null),
        "execution": execution.get("status").and_then(Value::as_str).unwrap_or(""),
        "executionTurn": execution.get("turnId").cloned().unwrap_or(Value::Null),
        "delivery": delivery.get("status").and_then(Value::as_str).unwrap_or(""),
        "review": review.get("decision").and_then(Value::as_str).unwrap_or(""),
        "publishedAt": publication.get("requestedAt").cloned().unwrap_or(Value::Null),
        "revoked": is_truthy(row.get("revoked")),
    })
}

// ── Owner message classification & exact SequenceMatcher ─────────────────────

fn normalized(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == 'ß' {
            out.push_str("ss");
        } else {
            for lc in c.to_lowercase() {
                if lc.is_alphanumeric() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn first_sentence(text: &str) -> String {
    for piece in sentence_end_re().split(text.trim()) {
        let t = piece.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    String::new()
}

fn is_consent(text: &str) -> bool {
    let letters = normalized(text);
    let opening_piece = clause_end_re()
        .split(text)
        .find(|p| !p.trim().is_empty())
        .unwrap_or("");
    let opening = normalized(opening_piece);
    if approve_words_set().contains(opening.as_str()) {
        return true;
    }
    let letter_len = letters.chars().count();
    if letter_len > 0 && letter_len <= OPTION_REPLY_CHARS && letters.is_ascii() {
        return true;
    }
    letter_len <= SHORT_REPLY_CHARS
        && approve_prefixes()
            .iter()
            .any(|prefix| letters.starts_with(prefix))
}

/// Exact CPython `difflib.SequenceMatcher(None, a, b).ratio()` (Ratcliff/Obershelp).
fn sequence_matcher_ratio(a_str: &str, b_str: &str) -> f64 {
    let a: Vec<char> = a_str.chars().collect();
    let b: Vec<char> = b_str.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, &ch) in b.iter().enumerate() {
        b2j.entry(ch).or_default().push(j);
    }
    // CPython autojunk for len(b) >= 200
    let n = b.len();
    if n >= 200 {
        let ntest = n / 100 + 1;
        b2j.retain(|_, idxs| idxs.len() <= ntest);
    }

    let find_longest_match =
        |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
            let mut besti = alo;
            let mut bestj = blo;
            let mut bestsize = 0usize;
            let mut j2len: HashMap<usize, usize> = HashMap::new();
            for (i, ch) in a.iter().enumerate().take(ahi).skip(alo) {
                let mut newj2len: HashMap<usize, usize> = HashMap::new();
                if let Some(js) = b2j.get(ch) {
                    for &j in js {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let prev = if j > 0 {
                            j2len.get(&(j - 1)).copied().unwrap_or(0)
                        } else {
                            0
                        };
                        let k = prev + 1;
                        newj2len.insert(j, k);
                        if k > bestsize {
                            besti = i + 1 - k;
                            bestj = j + 1 - k;
                            bestsize = k;
                        }
                    }
                }
                j2len = newj2len;
            }
            (besti, bestj, bestsize)
        };

    let mut queue = vec![(0usize, a.len(), 0usize, b.len())];
    let mut matches = 0usize;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(alo, ahi, blo, bhi);
        if k > 0 {
            matches += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    (2.0 * matches as f64) / (total as f64)
}

fn classify_owner_message(
    text: &str,
    after_failure: bool,
    after_stop: bool,
    after_question: bool,
    earlier: &[String],
) -> &'static str {
    let head = first_sentence(text);
    let letters = normalized(text);
    if after_failure || recover_re().is_match(&head).unwrap_or(false) {
        return "recover";
    }
    if is_consent(text)
        || approve_re().is_match(text).unwrap_or(false)
        || (after_question && letters.chars().count() <= SHORT_REPLY_CHARS)
    {
        return "approve";
    }
    if after_stop || correct_re().is_match(&head).unwrap_or(false) {
        return "correct";
    }
    if repeat_re().is_match(&head).unwrap_or(false)
        || (!letters.is_empty()
            && earlier.iter().any(|prior| {
                sequence_matcher_ratio(&letters, &normalized(prior)) >= REPEAT_SIMILARITY
            }))
    {
        return "repeat";
    }
    "new"
}

// ── 7 Metrics ────────────────────────────────────────────────────────────────

fn roles_map(evidence: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(convs) = evidence.get("conversations").and_then(Value::as_object) {
        for (cid, row) in convs {
            if let Some(role) = row.get("role").and_then(Value::as_str) {
                map.insert(cid.clone(), role.to_string());
            }
        }
    }
    map
}

fn asks_owner(turn: &Value) -> bool {
    let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind == "coordinator_report.decision" || kind == "coordinator_report.blocked" {
        return true;
    }
    let pres = turn
        .get("presentation")
        .and_then(Value::as_str)
        .unwrap_or("");
    if pres.starts_with("router-question-relay") {
        return true;
    }
    turn.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|t| t.get("name").and_then(Value::as_str) == Some("ask_human"))
        })
}

fn is_owner_message(turn: &Value, roles: &HashMap<String, String>) -> bool {
    let actor = turn.get("actor").and_then(Value::as_str).unwrap_or("");
    let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
    let conv = turn.get("conv").and_then(Value::as_str).unwrap_or("");
    let role_ok = roles
        .get(conv)
        .is_some_and(|r| HARNESS_ROLES.contains(&r.as_str()));
    let init_ok = matches!(turn.get("initiator"), None | Some(Value::Null))
        || turn.get("initiator").and_then(Value::as_str) == Some("human");
    let forwarded = is_truthy(turn.get("forwarded"));
    actor == "human" && kind == "input" && role_ok && init_ok && !forwarded
}

fn owner_interventions(evidence: &Value, days: &[String]) -> Value {
    let empty_vec = Vec::new();
    let turns = evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let attempts = evidence
        .get("attempts")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let approvals = evidence
        .get("approvals")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let roles = roles_map(evidence);

    let mut by_conv: HashMap<String, Vec<&Value>> = HashMap::new();
    let mut by_turn: HashMap<(String, String), &Value> = HashMap::new();
    for turn in turns {
        let conv = turn
            .get("conv")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        by_conv.entry(conv.clone()).or_default().push(turn);
        if let Some(tid) = turn.get("turn").and_then(Value::as_str) {
            by_turn.insert((conv, tid.to_string()), turn);
        }
    }
    for list in by_conv.values_mut() {
        list.sort_by_key(|t| {
            (
                val_as_i64(t.get("created")).unwrap_or(0),
                val_as_i64(t.get("ordinal")).unwrap_or(0),
            )
        });
    }

    let mut owner_msgs: Vec<&Value> = turns
        .iter()
        .filter(|t| is_owner_message(t, &roles))
        .collect();
    owner_msgs.sort_by_key(|t| val_as_i64(t.get("created")).unwrap_or(0));

    let mut rows: Vec<Value> = Vec::new();
    let mut earlier: Vec<String> = Vec::new();
    for message in &owner_msgs {
        let conv = message.get("conv").and_then(Value::as_str).unwrap_or("");
        let msg_created = val_as_i64(message.get("created")).unwrap_or(0);
        let before: Vec<&Value> = by_conv
            .get(conv)
            .map(|list| {
                list.iter()
                    .copied()
                    .filter(|t| {
                        t.get("actor").and_then(Value::as_str) == Some("assistant")
                            && val_as_i64(t.get("created")).unwrap_or(0) < msg_created
                    })
                    .collect()
            })
            .unwrap_or_default();
        let model: Vec<&Value> = before
            .iter()
            .copied()
            .filter(|t| {
                let kind = t.get("kind").and_then(Value::as_str).unwrap_or("");
                let status = t.get("status").and_then(Value::as_str).unwrap_or("");
                MODEL_TURN_KINDS.contains(&kind) && status != "running"
            })
            .collect();
        let previous = model.last().copied();
        let asked = previous
            .and_then(|p| p.get("parent").and_then(Value::as_str))
            .and_then(|pid| by_turn.get(&(conv.to_string(), pid.to_string())).copied());
        let after_failure = previous
            .is_some_and(|p| p.get("status").and_then(Value::as_str) == Some("failed"))
            && asked.is_some_and(|a| is_owner_message(a, &roles));
        let after_stop = previous.is_some_and(|p| {
            p.get("status").and_then(Value::as_str) == Some("interrupted")
                && p.get("cause").and_then(Value::as_str) == Some("user_abort")
        });
        let after_question = before.last().is_some_and(|b| asks_owner(b));
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let label =
            classify_owner_message(&text, after_failure, after_stop, after_question, &earlier);
        earlier.push(text);
        rows.push(json!({
            "day": local_day(msg_created),
            "class": label,
            "conv": conv,
            "turn": message.get("turn").cloned().unwrap_or(Value::Null),
            "channel": message.get("channel").cloned().unwrap_or(Value::Null),
        }));
    }

    let start = val_as_i64(evidence.get("window").and_then(|w| w.get("start"))).unwrap_or(0);
    let end = val_as_i64(evidence.get("window").and_then(|w| w.get("end"))).unwrap_or(0);
    let act_re = owner_action_re();
    let mut actions_count = 0usize;
    for a in attempts {
        let cmd = a.get("command").and_then(Value::as_str).unwrap_or("");
        let created = val_as_i64(a.get("created")).unwrap_or(0);
        if act_re.is_match(cmd) && start <= created && created < end {
            actions_count += 1;
            let op = a.get("operation").and_then(Value::as_str).unwrap_or("");
            let label = if op == "answer_guidance" {
                "approve"
            } else {
                "recover"
            };
            rows.push(json!({
                "day": local_day(created),
                "class": label,
                "conv": a.get("conv").cloned().unwrap_or(Value::Null),
                "turn": a.get("turn").cloned().unwrap_or(Value::Null),
                "action": op,
            }));
        }
    }

    let mut decisions_count = 0usize;
    for a in approvals {
        if a.get("decidedBy").and_then(Value::as_str) != Some("ui") {
            continue;
        }
        let decided_ms = val_as_f64(a.get("decided")).unwrap_or(0.0) * 1000.0;
        if (start as f64) <= decided_ms && decided_ms < (end as f64) {
            decisions_count += 1;
            let action_name = val_as_str_or_empty(a.get("action"));
            rows.push(json!({
                "day": local_day(decided_ms as i64),
                "class": "approve",
                "conv": Value::Null,
                "turn": Value::Null,
                "action": format!("lifecycle_{action_name}"),
            }));
        }
    }

    let mut per_day: HashMap<String, BTreeMap<String, usize>> =
        days.iter().map(|d| (d.clone(), BTreeMap::new())).collect();
    let mut by_class: BTreeMap<String, usize> = BTreeMap::new();
    let mut interventions = 0usize;
    let mut messages = 0usize;
    for row in &rows {
        let day = row
            .get("day")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cls = row
            .get("class")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        *per_day
            .entry(day)
            .or_default()
            .entry(cls.clone())
            .or_insert(0) += 1;
        *by_class.entry(cls.clone()).or_insert(0) += 1;
        if INTERVENTION_CLASSES.contains(&cls.as_str()) {
            interventions += 1;
        }
        if row.get("action").is_none() {
            messages += 1;
        }
    }

    let mut per_day_out = Map::new();
    let mut int_per_day = Map::new();
    for day in days {
        let counts = per_day.get(day);
        let mut day_map = Map::new();
        let mut int_sum = 0usize;
        if let Some(m) = counts {
            for (k, &v) in m {
                day_map.insert(k.clone(), json!(v));
                if INTERVENTION_CLASSES.contains(&k.as_str()) {
                    int_sum += v;
                }
            }
        }
        per_day_out.insert(day.clone(), Value::Object(day_map));
        int_per_day.insert(day.clone(), json!(int_sum));
    }
    let mut by_class_out = Map::new();
    for (k, v) in by_class {
        by_class_out.insert(k, json!(v));
    }
    let mean_per_day = if days.is_empty() {
        Value::Null
    } else {
        json!(interventions as f64 / days.len() as f64)
    };

    json!({
        "messages": messages,
        "uiActions": actions_count + decisions_count,
        "interventions": interventions,
        "perDay": Value::Object(per_day_out),
        "interventionsPerDay": Value::Object(int_per_day),
        "meanPerDay": mean_per_day,
        "byClass": Value::Object(by_class_out),
        "rows": rows,
    })
}

fn owner_needed_share(evidence: &Value, days: &[String]) -> Value {
    let empty_vec = Vec::new();
    let turns = evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let approvals = evidence
        .get("approvals")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let roles = roles_map(evidence);

    let mut total: HashMap<String, usize> = HashMap::new();
    let mut needed: HashMap<String, usize> = HashMap::new();
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();

    for turn in turns {
        let conv = turn.get("conv").and_then(Value::as_str).unwrap_or("");
        if !roles
            .get(conv)
            .is_some_and(|r| HARNESS_ROLES.contains(&r.as_str()))
        {
            continue;
        }
        let day = local_day(val_as_i64(turn.get("created")).unwrap_or(0));
        for tool in turn
            .get("tools")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            if tool.get("status").and_then(Value::as_str) == Some("rejected") {
                continue;
            }
            *total.entry(day.clone()).or_insert(0) += 1;
            let tname = tool.get("name").and_then(Value::as_str).unwrap_or("");
            let attn = tool.get("attention").and_then(Value::as_str).unwrap_or("");
            let arg_kind = tool
                .get("args")
                .and_then(|a| a.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let kind = if tname == "ask_human" {
                Some("ask_human")
            } else if attn == "interactive" {
                Some("approval_tool")
            } else if tname == "report_to_user" && (arg_kind == "decision" || arg_kind == "blocked")
            {
                Some("decision_report")
            } else {
                None
            };
            if let Some(k) = kind {
                *needed.entry(day.clone()).or_insert(0) += 1;
                *kinds.entry(k).or_insert(0) += 1;
            }
        }
    }

    let start = val_as_i64(evidence.get("window").and_then(|w| w.get("start"))).unwrap_or(0);
    let end = val_as_i64(evidence.get("window").and_then(|w| w.get("end"))).unwrap_or(0);
    for approval in approvals {
        let requested = val_as_f64(approval.get("requested")).unwrap_or(0.0) * 1000.0;
        if (start as f64) <= requested && requested <= (end as f64) {
            let day = local_day(requested as i64);
            *needed.entry(day.clone()).or_insert(0) += 1;
            *total.entry(day).or_insert(0) += 1;
            *kinds.entry("lifecycle_approval").or_insert(0) += 1;
        }
    }

    let actions: usize = total.values().sum();
    let asks: usize = needed.values().sum();
    let mut kinds_out = Map::new();
    for (k, v) in kinds {
        kinds_out.insert(k.to_string(), json!(v));
    }
    let mut per_day_out = Map::new();
    for day in days {
        let d_tot = total.get(day).copied().unwrap_or(0);
        let d_need = needed.get(day).copied().unwrap_or(0);
        per_day_out.insert(
            day.clone(),
            json!({
                "actions": d_tot,
                "ownerNeeded": d_need,
                "share": ratio(d_need as f64, d_tot as f64),
            }),
        );
    }
    json!({
        "actions": actions,
        "ownerNeeded": asks,
        "share": ratio(asks as f64, actions as f64),
        "byKind": Value::Object(kinds_out),
        "perDay": Value::Object(per_day_out),
    })
}

fn worker_starts(evidence: &Value, days: &[String]) -> Value {
    let empty_vec = Vec::new();
    let turns = evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let roles = roles_map(evidence);
    let start = val_as_i64(evidence.get("window").and_then(|w| w.get("start"))).unwrap_or(0);
    let end = val_as_i64(evidence.get("window").and_then(|w| w.get("end"))).unwrap_or(0);

    struct CallInfo {
        start: Option<i64>,
        result: Value,
        exec: String,
    }
    let mut calls: IndexMap<String, CallInfo> = IndexMap::new();
    let mut rejected = 0usize;
    let mut refused_births: HashSet<String> = HashSet::new();

    for turn in turns {
        let conv = turn.get("conv").and_then(Value::as_str).unwrap_or("");
        if !roles
            .get(conv)
            .is_some_and(|r| ROUTER_ROLES.contains(&r.as_str()))
        {
            continue;
        }
        let turn_id = val_as_str_or_empty(turn.get("turn"));
        for tool in turn
            .get("tools")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            if let Some(fts) = tool
                .get("result")
                .and_then(|r| r.get("failedToStart"))
                .and_then(Value::as_array)
            {
                for item in fts {
                    if let Some(s) = item.as_str() {
                        refused_births.insert(s.to_string());
                    }
                }
            }
            if tool.get("name").and_then(Value::as_str) != Some("delegate_project_work") {
                continue;
            }
            let t_start = val_as_i64(tool.get("start"));
            let t_start_val = t_start.unwrap_or(0);
            if !(start <= t_start_val && t_start_val < end) {
                continue;
            }
            if tool.get("status").and_then(Value::as_str) == Some("rejected") {
                rejected += 1;
                continue;
            }
            let result = tool.get("result").cloned().unwrap_or_else(|| json!({}));
            let key = result
                .get("assignment_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let st_str = match tool.get("start") {
                        Some(Value::Null) | None => "None".to_string(),
                        Some(v) => v.to_string(),
                    };
                    format!("refused:{turn_id}:{st_str}")
                });
            let exec = tool
                .get("exec")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let replace = match calls.get(&key) {
                None => true,
                Some(prev) => t_start_val < prev.start.unwrap_or(0),
            };
            if replace {
                calls.insert(
                    key,
                    CallInfo {
                        start: t_start,
                        result,
                        exec,
                    },
                );
            }
        }
    }

    let mut outcomes: BTreeMap<&str, usize> = BTreeMap::new();
    let mut latencies: Vec<f64> = Vec::new();
    let mut per_day: HashMap<String, BTreeMap<&str, usize>> =
        days.iter().map(|d| (d.clone(), BTreeMap::new())).collect();
    let tasks_obj = evidence.get("tasks").and_then(Value::as_object);

    for (key, call) in &calls {
        let worker = call
            .result
            .get("conversation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let first: Option<i64> = worker
            .and_then(|w| tasks_obj.and_then(|t| t.get(w)).and_then(Value::as_array))
            .and_then(|rows| {
                rows.iter()
                    .filter_map(|r| val_as_i64(r.get("created")).filter(|&v| v != 0))
                    .min()
            });
        let call_start = call.start.filter(|&v| v != 0);
        if let (Some(f), Some(cs)) = (first, call_start) {
            if f < cs - 1000 {
                continue;
            }
        }
        let outcome = if (call.exec != "ok" && !call.exec.is_empty())
            || worker.is_none()
            || call.result.get("status").and_then(Value::as_str) == Some("failed_to_start")
        {
            "refused"
        } else if let Some(f) = first {
            if call.result.get("dispatch").and_then(Value::as_str) != Some("deferred") {
                if let Some(cs) = call.start {
                    latencies.push((f - cs) as f64 / 1000.0);
                }
            }
            "started"
        } else if refused_births.contains(key) {
            "refused"
        } else {
            "not_started"
        };
        *outcomes.entry(outcome).or_insert(0) += 1;
        if let Some(cs) = call_start {
            *per_day
                .entry(local_day(cs))
                .or_default()
                .entry(outcome)
                .or_insert(0) += 1;
        }
    }

    let attempts_total: usize = outcomes.values().sum();
    let started = outcomes.get("started").copied().unwrap_or(0);
    let mut outcomes_out = Map::new();
    for (k, v) in outcomes {
        outcomes_out.insert(k.to_string(), json!(v));
    }
    let mut per_day_out = Map::new();
    for day in days {
        let mut dm = Map::new();
        if let Some(m) = per_day.get(day) {
            for (k, &v) in m {
                dm.insert((*k).to_string(), json!(v));
            }
        }
        per_day_out.insert(day.clone(), Value::Object(dm));
    }
    json!({
        "attempts": attempts_total,
        "outcomes": Value::Object(outcomes_out),
        "rejectedCalls": rejected,
        "successRate": ratio(started as f64, attempts_total as f64),
        "latencySeconds": {
            "p50": percentile(&latencies, 0.5),
            "p95": percentile(&latencies, 0.95),
            "n": latencies.len(),
        },
        "perDay": Value::Object(per_day_out),
    })
}

fn mttr(evidence: &Value, _days: &[String]) -> Value {
    let empty_vec = Vec::new();
    let roles = roles_map(evidence);
    let mut sorted_turns: Vec<&Value> = evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
        .iter()
        .collect();
    sorted_turns.sort_by_key(|t| val_as_i64(t.get("created")).unwrap_or(0));

    let mut created: HashMap<String, i64> = HashMap::new();
    let mut sources: HashMap<String, String> = HashMap::new();
    let mut resolved: HashMap<String, Option<i64>> = HashMap::new();
    let mut backlog: Value = Value::Null;
    let notice_re = signal_notice_re();
    let open_re = open_signal_count_re();

    for turn in sorted_turns {
        let conv = turn.get("conv").and_then(Value::as_str).unwrap_or("");
        if roles.get(conv).map(String::as_str) != Some(ROLE_WATCHDOG) {
            continue;
        }
        let text = turn.get("text").and_then(Value::as_str).unwrap_or("");
        for cap in notice_re.captures_iter(text) {
            let sid = cap[1].to_string();
            let src = cap[2].to_string();
            if let Ok(ndt) = NaiveDateTime::parse_from_str(&cap[3], "%Y-%m-%d %H:%M:%S") {
                let ms = ndt.and_utc().timestamp_millis();
                created.entry(sid.clone()).or_insert(ms);
                sources.entry(sid).or_insert(src);
            }
        }
        if let Some(last_cap) = open_re.captures_iter(text).last() {
            if let Ok(cnt) = last_cap[1].parse::<i64>() {
                backlog = json!({
                    "at": turn.get("created").cloned().unwrap_or(Value::Null),
                    "open": cnt,
                });
            }
        }
        for tool in turn
            .get("tools")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            if tool.get("name").and_then(Value::as_str) != Some("watchdog_resolve_signals")
                || tool.get("exec").and_then(Value::as_str) != Some("ok")
            {
                continue;
            }
            let tool_end = val_as_i64(tool.get("end"));
            for rec in tool
                .get("result")
                .and_then(|r| r.get("records"))
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec)
            {
                let Some(sid) = rec.get("signalId").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(cat) = val_as_i64(rec.get("createdAt")).filter(|&v| v != 0) {
                    created.entry(sid.to_string()).or_insert(cat);
                }
                let src = rec
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                sources.entry(sid.to_string()).or_insert(src);
                let res_at = val_as_i64(rec.get("resolvedAt"))
                    .filter(|&v| v != 0)
                    .or(tool_end);
                resolved.entry(sid.to_string()).or_insert(res_at);
            }
            for sid_val in tool
                .get("args")
                .and_then(|a| a.get("signal_ids"))
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec)
            {
                if let Some(sid) = sid_val.as_str() {
                    resolved.entry(sid.to_string()).or_insert(tool_end);
                }
            }
        }
    }

    let start = val_as_i64(evidence.get("window").and_then(|w| w.get("start"))).unwrap_or(0);
    let cohort: Vec<String> = created
        .iter()
        .filter(|(_, &ms)| ms >= start)
        .map(|(sid, _)| sid.clone())
        .collect();
    let mut repaired: Vec<f64> = Vec::new();
    let mut by_source: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for sid in &cohort {
        if let Some(Some(res_ms)) = resolved.get(sid).copied() {
            let c_ms = created[sid];
            if res_ms != 0 && res_ms >= c_ms {
                repaired.push((res_ms - c_ms) as f64 / 60_000.0);
            }
            let src = sources
                .get(sid)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "unknown".to_string());
            by_source
                .entry(src)
                .or_default()
                .push((res_ms - c_ms) as f64 / 60_000.0);
        }
    }
    let resolved_without_open = resolved
        .keys()
        .filter(|sid| !created.contains_key(*sid))
        .count();
    let mean = if repaired.is_empty() {
        None
    } else {
        Some(repaired.iter().sum::<f64>() / repaired.len() as f64)
    };
    let mut by_source_out = Map::new();
    for (src, vals) in by_source {
        by_source_out.insert(
            src,
            json!({
                "n": vals.len(),
                "p50": percentile(&vals, 0.5),
            }),
        );
    }
    json!({
        "signalsOpened": cohort.len(),
        "resolved": repaired.len(),
        "unresolvedSeen": cohort.len().saturating_sub(repaired.len()),
        "resolvedWithoutOpenTime": resolved_without_open,
        "mttrMinutes": {
            "mean": mean,
            "p50": percentile(&repaired, 0.5),
            "p90": percentile(&repaired, 0.9),
        },
        "bySource": Value::Object(by_source_out),
        "openBacklog": backlog,
    })
}

fn throughput(evidence: &Value, days: &[String]) -> Value {
    let empty_vec = Vec::new();
    let start = val_as_i64(evidence.get("window").and_then(|w| w.get("start"))).unwrap_or(0);
    let end = val_as_i64(evidence.get("window").and_then(|w| w.get("end"))).unwrap_or(0);

    let mut turns_by_key: HashMap<(String, String), &Value> = HashMap::new();
    for t in evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
    {
        let conv = val_as_str_or_empty(t.get("conv"));
        let tid = val_as_str_or_empty(t.get("turn"));
        turns_by_key.insert((conv, tid), t);
    }

    let mut dedup: IndexMap<String, &Value> = IndexMap::new();
    for row in evidence
        .get("assignments")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
    {
        let aid = val_as_str_or_empty(row.get("assignment"));
        dedup.insert(aid, row);
    }

    let mut completed: HashMap<String, usize> = HashMap::new();
    let mut delivered: HashMap<String, usize> = HashMap::new();
    let mut unsuccessful: BTreeMap<String, usize> = BTreeMap::new();
    let mut states: BTreeMap<String, usize> = BTreeMap::new();

    for row in dedup.values() {
        let worker = val_as_str_or_empty(row.get("worker"));
        let exec_turn = val_as_str_or_empty(row.get("executionTurn"));
        let Some(turn) = turns_by_key.get(&(worker, exec_turn)).copied() else {
            continue;
        };
        let t_status = turn.get("status").and_then(Value::as_str).unwrap_or("");
        let finished = val_as_i64(turn.get("updated")).unwrap_or(0);
        if t_status == "running" || !(start <= finished && finished < end) {
            continue;
        }
        let exec = row.get("execution").and_then(Value::as_str).unwrap_or("");
        if exec != "completed" || t_status != "completed" {
            let key = if !exec.is_empty() { exec } else { t_status };
            *unsuccessful.entry(key.to_string()).or_insert(0) += 1;
            continue;
        }
        *completed.entry(local_day(finished)).or_insert(0) += 1;
        let del = row.get("delivery").and_then(Value::as_str).unwrap_or("");
        let st_key = if del.is_empty() { "none" } else { del };
        *states.entry(st_key.to_string()).or_insert(0) += 1;
        if del == "delivered" {
            let published = val_as_f64(row.get("publishedAt"))
                .filter(|&v| v != 0.0)
                .map(|s| (s * 1000.0) as i64)
                .unwrap_or(finished);
            let clipped = published.max(finished).min(end - 1);
            *delivered.entry(local_day(clipped)).or_insert(0) += 1;
        }
    }

    let total_completed: usize = completed.values().sum();
    let total_delivered: usize = delivered.values().sum();
    let mut comp_day = Map::new();
    let mut del_day = Map::new();
    for day in days {
        comp_day.insert(day.clone(), json!(completed.get(day).copied().unwrap_or(0)));
        del_day.insert(day.clone(), json!(delivered.get(day).copied().unwrap_or(0)));
    }
    let mut states_out = Map::new();
    for (k, v) in states {
        states_out.insert(k, json!(v));
    }
    let mut uns_out = Map::new();
    for (k, v) in unsuccessful {
        uns_out.insert(k, json!(v));
    }
    json!({
        "completed": total_completed,
        "delivered": total_delivered,
        "completedPerDay": Value::Object(comp_day),
        "deliveredPerDay": Value::Object(del_day),
        "meanCompletedPerDay": if days.is_empty() { Value::Null } else { json!(total_completed as f64 / days.len() as f64) },
        "meanDeliveredPerDay": if days.is_empty() { Value::Null } else { json!(total_delivered as f64 / days.len() as f64) },
        "deliveryStateOfCompleted": Value::Object(states_out),
        "endedUnsuccessfully": Value::Object(uns_out),
    })
}

fn cost(evidence: &Value, days: &[String], completed: usize) -> Value {
    let empty_vec = Vec::new();
    let roles = roles_map(evidence);
    let mut by_role: BTreeMap<String, f64> = BTreeMap::new();
    let mut per_day: HashMap<String, f64> = HashMap::new();
    let mut unknown = 0usize;

    for turn in evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
    {
        if turn.get("actor").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let conv = turn.get("conv").and_then(Value::as_str).unwrap_or("");
        let Some(role) = roles.get(conv) else {
            continue;
        };
        if !HARNESS_ROLES.contains(&role.as_str()) {
            continue;
        }
        let Some(cost_usd) = turn.get("costUsd").and_then(Value::as_f64) else {
            let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
            if MODEL_TURN_KINDS.contains(&kind) {
                unknown += 1;
            }
            continue;
        };
        *by_role.entry(role.clone()).or_insert(0.0) += cost_usd;
        let day = local_day(val_as_i64(turn.get("created")).unwrap_or(0));
        *per_day.entry(day).or_insert(0.0) += cost_usd;
    }

    let total: f64 = by_role.values().sum();
    let worker_total = by_role.get(ROLE_WORKER).copied().unwrap_or(0.0);
    let mut by_role_out = Map::new();
    for (r, v) in &by_role {
        by_role_out.insert(r.clone(), json!(round2(*v)));
    }
    let mut per_day_out = Map::new();
    for day in days {
        per_day_out.insert(
            day.clone(),
            json!(round2(per_day.get(day).copied().unwrap_or(0.0))),
        );
    }
    json!({
        "totalUsd": total,
        "byRoleUsd": Value::Object(by_role_out),
        "perDayUsd": Value::Object(per_day_out),
        "perCompletedTaskUsd": ratio(total, completed as f64),
        "workerPerCompletedTaskUsd": ratio(worker_total, completed as f64),
        "modelTurnsWithoutCost": unknown,
    })
}

fn router_outages(
    model_turns: &[&Value],
    attempts: &HashMap<String, &Value>,
    end: i64,
) -> Vec<(i64, i64)> {
    let mut intervals: Vec<(i64, i64)> = Vec::new();
    let mut down_since: Option<i64> = None;
    let mut served_until: Option<i64> = None;

    for turn in model_turns {
        let tid = turn.get("turn").and_then(Value::as_str).unwrap_or("");
        let created = val_as_i64(turn.get("created")).unwrap_or(0);
        let updated = val_as_i64(turn.get("updated")).filter(|&v| v != 0);
        let began = attempts
            .get(tid)
            .and_then(|a| val_as_i64(a.get("started")))
            .filter(|&v| v != 0)
            .unwrap_or(created);
        let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
        let has_tools = turn
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let worked = status == "completed" || has_tools;

        if worked {
            if let Some(ds) = down_since {
                intervals.push((ds, began.max(ds)));
                down_since = None;
            }
        }
        if status == "completed" {
            served_until = Some(served_until.unwrap_or(0).max(updated.unwrap_or(began)));
        } else if worked {
            down_since = Some(updated.unwrap_or(began));
        } else if down_since.is_none() {
            down_since = Some(created.max(served_until.unwrap_or(0)));
        }
    }
    if let Some(ds) = down_since {
        intervals.push((ds, end));
    }
    intervals.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (low, high) in intervals {
        if let Some(last) = merged.last_mut() {
            if low <= last.1 {
                last.1 = last.1.max(high);
                continue;
            }
        }
        merged.push((low, high));
    }
    merged
}

fn availability(evidence: &Value, _days: &[String]) -> Value {
    let empty_vec = Vec::new();
    let start = val_as_i64(evidence.get("window").and_then(|w| w.get("start"))).unwrap_or(0);
    let end = val_as_i64(evidence.get("window").and_then(|w| w.get("end"))).unwrap_or(0);

    let mut attempts_by_conv: HashMap<String, HashMap<String, &Value>> = HashMap::new();
    for a in evidence
        .get("attempts")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
    {
        let conv = val_as_str_or_empty(a.get("conv"));
        let tid = val_as_str_or_empty(a.get("turn"));
        attempts_by_conv.entry(conv).or_default().insert(tid, a);
    }

    let turns = evidence
        .get("turns")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let empty_attempts: HashMap<String, &Value> = HashMap::new();
    let mut rows = Map::new();
    let mut settled_total = 0usize;
    let mut completed_total = 0usize;
    let mut down_min_total = 0.0_f64;
    let mut span_min_total = 0.0_f64;
    let mut worst_avail: Option<f64> = None;

    if let Some(convs) = evidence.get("conversations").and_then(Value::as_object) {
        for (cid, row) in convs {
            let role = row.get("role").and_then(Value::as_str).unwrap_or("");
            if !ROUTER_ROLES.contains(&role) {
                continue;
            }
            let mut model: Vec<&Value> = turns
                .iter()
                .filter(|t| {
                    t.get("conv").and_then(Value::as_str) == Some(cid.as_str())
                        && t.get("actor").and_then(Value::as_str) == Some("assistant")
                        && MODEL_TURN_KINDS
                            .contains(&t.get("kind").and_then(Value::as_str).unwrap_or(""))
                        && SETTLED.contains(&t.get("status").and_then(Value::as_str).unwrap_or(""))
                })
                .collect();
            if model.is_empty() {
                continue;
            }
            model.sort_by_key(|t| {
                (
                    val_as_i64(t.get("created")).unwrap_or(0),
                    val_as_i64(t.get("ordinal")).unwrap_or(0),
                )
            });

            let mut completed_cnt = 0usize;
            let mut failed_cnt = 0usize;
            let mut interrupted_cnt = 0usize;
            for t in &model {
                match t.get("status").and_then(Value::as_str).unwrap_or("") {
                    "completed" => completed_cnt += 1,
                    "failed" => failed_cnt += 1,
                    "interrupted" => interrupted_cnt += 1,
                    _ => {}
                }
            }
            let att = attempts_by_conv.get(cid).unwrap_or(&empty_attempts);
            let outages = router_outages(&model, att, end);
            let conv_created = val_as_i64(row.get("created"))
                .filter(|&v| v != 0)
                .unwrap_or(start);
            let observed_from = start.max(conv_created);
            let span = (end - observed_from).max(1);
            let clipped: Vec<(i64, i64)> = outages
                .into_iter()
                .filter_map(|(a, b)| {
                    let lo = a.max(observed_from);
                    let hi = b.min(end);
                    if hi > lo {
                        Some((lo, hi))
                    } else {
                        None
                    }
                })
                .collect();
            let down: i64 = clipped.iter().map(|(a, b)| b - a).sum();
            let longest: i64 = clipped.iter().map(|(a, b)| b - a).max().unwrap_or(0);
            let down_min = down as f64 / 60_000.0;
            let span_min = span as f64 / 60_000.0;
            let avail = 1.0 - (down as f64) / (span as f64);

            settled_total += model.len();
            completed_total += completed_cnt;
            down_min_total += down_min;
            span_min_total += span_min;
            worst_avail = Some(worst_avail.map_or(avail, |w| w.min(avail)));

            rows.insert(
                cid.clone(),
                json!({
                    "role": role,
                    "title": row.get("title").cloned().unwrap_or(Value::String(String::new())),
                    "turns": model.len(),
                    "completed": completed_cnt,
                    "failed": failed_cnt,
                    "interrupted": interrupted_cnt,
                    "successRate": completed_cnt as f64 / model.len() as f64,
                    "downMinutes": down_min,
                    "spanMinutes": span_min,
                    "availability": avail,
                    "longestOutageMinutes": longest as f64 / 60_000.0,
                    "outages": clipped.into_iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
                }),
            );
        }
    }

    let overall_avail = if span_min_total != 0.0 {
        Some(1.0 - down_min_total / span_min_total)
    } else {
        None
    };
    json!({
        "turns": settled_total,
        "completed": completed_total,
        "successRate": ratio(completed_total as f64, settled_total as f64),
        "availability": overall_avail,
        "worstAvailability": worst_avail,
        "routers": Value::Object(rows),
    })
}

fn compute(evidence: &Value) -> Value {
    let window = evidence.get("window").unwrap_or(&Value::Null);
    let start = val_as_i64(window.get("start")).unwrap_or(0);
    let end = val_as_i64(window.get("end")).unwrap_or(0);
    let days = window_days(start, end);
    let flow = throughput(evidence, &days);
    let completed = flow.get("completed").and_then(Value::as_u64).unwrap_or(0) as usize;
    let active_convs = evidence
        .get("conversations")
        .and_then(Value::as_object)
        .map(|m| {
            m.values()
                .filter(|r| val_as_i64(r.get("updated")).unwrap_or(0) >= start)
                .count()
        })
        .unwrap_or(0);
    let mut win_obj = window.as_object().cloned().unwrap_or_default();
    win_obj.insert("days".into(), json!(days));
    win_obj.insert("startLocal".into(), Value::String(local_iso(start)));
    win_obj.insert("endLocal".into(), Value::String(local_iso(end)));

    json!({
        "window": Value::Object(win_obj),
        "ownerInterventions": owner_interventions(evidence, &days),
        "ownerNeeded": owner_needed_share(evidence, &days),
        "workerStarts": worker_starts(evidence, &days),
        "mttr": mttr(evidence, &days),
        "throughput": flow,
        "cost": cost(evidence, &days, completed),
        "availability": availability(evidence, &days),
        "coverage": {
            "conversations": active_convs,
            "turns": evidence.get("turns").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            "assignments": evidence.get("assignments").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            "gaps": evidence.get("gaps").cloned().unwrap_or_else(|| json!([])),
            "reads": evidence.get("reads").cloned().unwrap_or(Value::Null),
        },
    })
}

// ── Merge evidence & private write ───────────────────────────────────────────

fn canonical_num_key(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "null".to_string(),
        Some(Value::Number(n)) => {
            if let Some(f) = n.as_f64() {
                format!("f:{}", f.to_bits())
            } else {
                n.to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn merge_evidence(documents: &[Value]) -> RpcResult<Value> {
    if documents.is_empty() {
        return Err(RpcError::value_error(
            "merge_evidence requires at least one document",
        ));
    }
    let mut ordered: Vec<&Value> = documents.iter().collect();
    ordered.sort_by_key(|d| val_as_i64(d.get("generatedAt")).unwrap_or(0));

    let min_start = ordered
        .iter()
        .map(|d| val_as_i64(d.get("window").and_then(|w| w.get("start"))).unwrap_or(0))
        .min()
        .unwrap_or(0);
    let max_end = ordered
        .iter()
        .map(|d| val_as_i64(d.get("window").and_then(|w| w.get("end"))).unwrap_or(0))
        .max()
        .unwrap_or(0);

    let mut conversations = Map::new();
    let mut turns: IndexMap<(String, String), Value> = IndexMap::new();
    let mut attempts: IndexMap<(String, String), Value> = IndexMap::new();
    let mut assignments: IndexMap<String, Value> = IndexMap::new();
    let mut approvals: IndexMap<(String, String), Value> = IndexMap::new();
    let mut tasks_by_conv: IndexMap<String, IndexMap<String, Value>> = IndexMap::new();
    let mut gaps: Vec<Value> = Vec::new();
    let mut req_total = 0i64;
    let mut bytes_total = 0i64;
    let empty_vec = Vec::new();

    for doc in &ordered {
        if let Some(convs) = doc.get("conversations").and_then(Value::as_object) {
            for (k, v) in convs {
                conversations.insert(k.clone(), v.clone());
            }
        }
        for row in doc
            .get("turns")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            let k = (
                val_as_str_or_empty(row.get("conv")),
                val_as_str_or_empty(row.get("turn")),
            );
            turns.insert(k, row.clone());
        }
        for row in doc
            .get("attempts")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            let k = (
                val_as_str_or_empty(row.get("conv")),
                val_as_str_or_empty(row.get("attempt")),
            );
            attempts.insert(k, row.clone());
        }
        for row in doc
            .get("assignments")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            assignments.insert(val_as_str_or_empty(row.get("assignment")), row.clone());
        }
        for row in doc
            .get("approvals")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            let k = (
                val_as_str_or_empty(row.get("action")),
                canonical_num_key(row.get("requested")),
            );
            approvals.insert(k, row.clone());
        }
        if let Some(tasks_obj) = doc.get("tasks").and_then(Value::as_object) {
            for (cid, rows_val) in tasks_obj {
                let entry = tasks_by_conv.entry(cid.clone()).or_default();
                for row in rows_val.as_array().unwrap_or(&empty_vec) {
                    entry.insert(val_as_str_or_empty(row.get("task")), row.clone());
                }
            }
        }
        for g in doc
            .get("gaps")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec)
        {
            gaps.push(g.clone());
        }
        if let Some(reads) = doc.get("reads").and_then(Value::as_object) {
            req_total += val_as_i64(reads.get("requests")).unwrap_or(0);
            bytes_total += val_as_i64(reads.get("bytes")).unwrap_or(0);
        }
    }

    let mut spans: Vec<(i64, i64)> = ordered
        .iter()
        .map(|d| {
            (
                val_as_i64(d.get("window").and_then(|w| w.get("start"))).unwrap_or(0),
                val_as_i64(d.get("window").and_then(|w| w.get("end"))).unwrap_or(0),
            )
        })
        .collect();
    spans.sort_unstable();
    let mut covered = min_start;
    for (low, high) in spans {
        if low > covered {
            gaps.push(json!({
                "gap": format!("no evidence for {} .. {}", local_day(covered), local_day(low - 1)),
            }));
        }
        covered = covered.max(high);
    }

    let mut tasks_out = Map::new();
    for (cid, m) in tasks_by_conv {
        tasks_out.insert(cid, Value::Array(m.into_values().collect()));
    }

    Ok(json!({
        "version": 1,
        "generatedAt": ordered.last().and_then(|d| d.get("generatedAt")).cloned().unwrap_or(Value::Null),
        "window": {"start": min_start, "end": max_end},
        "conversations": Value::Object(conversations),
        "turns": Value::Array(turns.into_values().collect()),
        "attempts": Value::Array(attempts.into_values().collect()),
        "tasks": Value::Object(tasks_out),
        "assignments": Value::Array(assignments.into_values().collect()),
        "approvals": Value::Array(approvals.into_values().collect()),
        "gaps": gaps,
        "reads": {"requests": req_total, "bytes": bytes_total},
    }))
}

fn write_private(path: &Path, text: &str) -> RpcResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                RpcError::os_error(format!("failed creating {}: {e}", parent.display()))
            })?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| RpcError::os_error(format!("failed opening {}: {e}", path.display())))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| RpcError::os_error(format!("failed chmod {}: {e}", path.display())))?;
        file.write_all(text.as_bytes())
            .map_err(|e| RpcError::os_error(format!("failed writing {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    {
        let mut file = fs::File::create(path)
            .map_err(|e| RpcError::os_error(format!("failed creating {}: {e}", path.display())))?;
        file.write_all(text.as_bytes())
            .map_err(|e| RpcError::os_error(format!("failed writing {}: {e}", path.display())))?;
    }
    Ok(())
}

// ── Markdown rendering ───────────────────────────────────────────────────────

fn insert_commas(digits: &str) -> String {
    let bytes = digits.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn fmt_commas_float(val: f64, decimals: usize) -> String {
    let neg = val.is_sign_negative() && val != 0.0;
    let formatted = format!("{:.decimals$}", val.abs());
    let (int_part, frac_part) = match formatted.split_once('.') {
        Some((i, f)) => (insert_commas(i), Some(f)),
        None => (insert_commas(&formatted), None),
    };
    let sign = if neg { "-" } else { "" };
    match frac_part {
        Some(f) => format!("{sign}{int_part}.{f}"),
        None => format!("{sign}{int_part}"),
    }
}

fn fmt_commas_i64(val: i64) -> String {
    if val < 0 {
        format!("-{}", insert_commas(&val.unsigned_abs().to_string()))
    } else {
        insert_commas(&val.to_string())
    }
}

fn fmt_val(val: Option<&Value>, kind: &str) -> String {
    let Some(v) = val else {
        return "n/a".to_string();
    };
    if v.is_null() {
        return "n/a".to_string();
    }
    let Some(f) = v.as_f64() else {
        return "n/a".to_string();
    };
    match kind {
        "%" => format!("{:.1}%", 100.0 * f),
        "$" => format!("${}", fmt_commas_float(f, 2)),
        "s" => format!("{} s", fmt_commas_float(f, 0)),
        "min" => format!("{} min", fmt_commas_float(f, 0)),
        _ => {
            if v.is_i64() || v.is_u64() {
                fmt_commas_i64(v.as_i64().unwrap_or(f as i64))
            } else {
                fmt_commas_float(f, 1)
            }
        }
    }
}

fn fmt_counts(val: Option<&Value>) -> String {
    let Some(obj) = val.and_then(Value::as_object) else {
        return "none".to_string();
    };
    if obj.is_empty() {
        return "none".to_string();
    }
    let mut pairs: Vec<(&String, i64)> = obj
        .iter()
        .map(|(k, v)| (k, val_as_i64(Some(v)).unwrap_or(0)))
        .collect();
    pairs.sort_by_key(|a| std::cmp::Reverse(a.1));
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn render(metrics: &Value) -> String {
    let empty_map = Map::new();
    let empty_vec = Vec::new();
    let owner = metrics.get("ownerInterventions").unwrap_or(&Value::Null);
    let need = metrics.get("ownerNeeded").unwrap_or(&Value::Null);
    let starts = metrics.get("workerStarts").unwrap_or(&Value::Null);
    let repair = metrics.get("mttr").unwrap_or(&Value::Null);
    let flow = metrics.get("throughput").unwrap_or(&Value::Null);
    let spend = metrics.get("cost").unwrap_or(&Value::Null);
    let avail = metrics.get("availability").unwrap_or(&Value::Null);
    let window = metrics.get("window").unwrap_or(&Value::Null);
    let coverage = metrics.get("coverage").unwrap_or(&Value::Null);

    let days: Vec<&str> = window
        .get("days")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let by_source = repair
        .get("bySource")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let sources_str = if by_source.is_empty() {
        "none".to_string()
    } else {
        by_source
            .iter()
            .map(|(src, row)| {
                let n = val_as_i64(row.get("n")).unwrap_or(0);
                format!("{src} {n} (p50 {})", fmt_val(row.get("p50"), "min"))
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    let start_local = truncate_chars(
        window
            .get("startLocal")
            .and_then(Value::as_str)
            .unwrap_or(""),
        16,
    );
    let end_local = truncate_chars(
        window.get("endLocal").and_then(Value::as_str).unwrap_or(""),
        16,
    );
    let o_msgs = val_as_i64(owner.get("messages")).unwrap_or(0);
    let o_ui = val_as_i64(owner.get("uiActions")).unwrap_or(0);
    let o_int = val_as_i64(owner.get("interventions")).unwrap_or(0);
    let n_asks = val_as_i64(need.get("ownerNeeded")).unwrap_or(0);
    let n_acts = val_as_i64(need.get("actions")).unwrap_or(0);
    let n_per_day = if days.is_empty() {
        Value::Null
    } else {
        json!(n_asks as f64 / days.len() as f64)
    };
    let lat = starts.get("latencySeconds").unwrap_or(&Value::Null);
    let mttr_min = repair.get("mttrMinutes").unwrap_or(&Value::Null);

    let mut role_pairs: Vec<(&String, &Value)> = spend
        .get("byRoleUsd")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map)
        .iter()
        .collect();
    role_pairs.sort_by(|a, b| a.0.cmp(b.0));
    let by_role_str = role_pairs
        .into_iter()
        .map(|(role, val)| format!("{role} {}", fmt_val(Some(val), "$")))
        .collect::<Vec<_>>()
        .join(", ");

    let mut lines = vec![
        format!("Harness metrics {start_local} → {end_local} ({} local days)", days.len()),
        String::new(),
        "| # | Metric | Baseline | Detail |".to_string(),
        "|---|---|---|---|".to_string(),
        format!(
            "| M1 | Owner interventions / day | {} | {o_int} of {} owner touches ({o_msgs} messages, {o_ui} UI actions): {} |",
            fmt_val(owner.get("meanPerDay"), "n"),
            o_msgs + o_ui,
            fmt_counts(owner.get("byClass")),
        ),
        format!(
            "| M2 | Agent actions that needed the owner | {} | {} of {} actions ({} / day): {} |",
            fmt_val(need.get("share"), "%"),
            fmt_commas_i64(n_asks),
            fmt_commas_i64(n_acts),
            fmt_val(Some(&n_per_day), "n"),
            fmt_counts(need.get("byKind")),
        ),
        format!(
            "| M3 | Worker-start success | {} | {} of {} delegations; {} malformed calls never ran |",
            fmt_val(starts.get("successRate"), "%"),
            fmt_counts(starts.get("outcomes")),
            val_as_i64(starts.get("attempts")).unwrap_or(0),
            val_as_i64(starts.get("rejectedCalls")).unwrap_or(0),
        ),
        format!(
            "| M3 | Worker-start latency p50 / p95 | {} / {} | delegate call → first Worker attempt, n={} |",
            fmt_val(lat.get("p50"), "s"),
            fmt_val(lat.get("p95"), "s"),
            val_as_i64(lat.get("n")).unwrap_or(0),
        ),
        format!(
            "| M4 | MTTR, Watchdog signal → resolved | {} median, {} mean | {} resolved of {} opened; by source {sources_str} |",
            fmt_val(mttr_min.get("p50"), "min"),
            fmt_val(mttr_min.get("mean"), "min"),
            val_as_i64(repair.get("resolved")).unwrap_or(0),
            val_as_i64(repair.get("signalsOpened")).unwrap_or(0),
        ),
        format!(
            "| M5 | Assignments completed / delivered per day | {} / {} | {} completed ({}); ended unsuccessfully: {} |",
            fmt_val(flow.get("meanCompletedPerDay"), "n"),
            fmt_val(flow.get("meanDeliveredPerDay"), "n"),
            val_as_i64(flow.get("completed")).unwrap_or(0),
            fmt_counts(flow.get("deliveryStateOfCompleted")),
            fmt_counts(flow.get("endedUnsuccessfully")),
        ),
        format!(
            "| M6 | Cost per completed task | {} | total {} ({by_role_str}) |",
            fmt_val(spend.get("perCompletedTaskUsd"), "$"),
            fmt_val(spend.get("totalUsd"), "$"),
        ),
        format!(
            "| M7 | Coordinator turn success | {} | {} of {} settled model turns |",
            fmt_val(avail.get("successRate"), "%"),
            val_as_i64(avail.get("completed")).unwrap_or(0),
            val_as_i64(avail.get("turns")).unwrap_or(0),
        ),
        format!(
            "| M7 | Coordinator availability (all / worst Router) | {} / {} | per Router below |",
            fmt_val(avail.get("availability"), "%"),
            fmt_val(avail.get("worstAvailability"), "%"),
        ),
        String::new(),
        "| Day | Interventions | Owner-needed share | Starts ok/all | Completed | Delivered | Cost |"
            .to_string(),
        "|---|---|---|---|---|---|---|".to_string(),
    ];

    for day in &days {
        let day_starts = starts
            .get("perDay")
            .and_then(|p| p.get(*day))
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let st_ok = val_as_i64(day_starts.get("started")).unwrap_or(0);
        let st_all: i64 = day_starts
            .values()
            .filter_map(|v| val_as_i64(Some(v)))
            .sum();
        let day_int =
            val_as_i64(owner.get("interventionsPerDay").and_then(|p| p.get(*day))).unwrap_or(0);
        let day_share = need
            .get("perDay")
            .and_then(|p| p.get(*day))
            .and_then(|d| d.get("share"));
        let day_comp =
            val_as_i64(flow.get("completedPerDay").and_then(|p| p.get(*day))).unwrap_or(0);
        let day_del =
            val_as_i64(flow.get("deliveredPerDay").and_then(|p| p.get(*day))).unwrap_or(0);
        let day_cost = spend.get("perDayUsd").and_then(|p| p.get(*day));
        lines.push(format!(
            "| {day} | {day_int} | {} | {st_ok}/{st_all} | {day_comp} | {day_del} | {} |",
            fmt_val(day_share, "%"),
            fmt_val(day_cost, "$"),
        ));
    }

    lines.push(String::new());
    lines.push(
        "| Router | Model turns | Success | Down | Longest outage | Availability |".to_string(),
    );
    lines.push("|---|---|---|---|---|---|".to_string());
    let mut routers: Vec<(&String, &Value)> = avail
        .get("routers")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map)
        .iter()
        .collect();
    routers.sort_by(|a, b| {
        let aa = val_as_f64(a.1.get("availability")).unwrap_or(0.0);
        let bb = val_as_f64(b.1.get("availability")).unwrap_or(0.0);
        aa.total_cmp(&bb)
    });
    for (cid, row) in routers {
        let role = row.get("role").and_then(Value::as_str).unwrap_or("");
        let turns_cnt = val_as_i64(row.get("turns")).unwrap_or(0);
        lines.push(format!(
            "| {role} {cid} | {turns_cnt} | {} | {} | {} | {} |",
            fmt_val(row.get("successRate"), "%"),
            fmt_val(row.get("downMinutes"), "min"),
            fmt_val(row.get("longestOutageMinutes"), "min"),
            fmt_val(row.get("availability"), "%"),
        ));
    }

    let gaps = coverage
        .get("gaps")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let mut gap_suffix = String::new();
    for g in gaps {
        gap_suffix.push_str("\n- ");
        gap_suffix.push_str(&g.to_string());
    }
    lines.push(String::new());
    lines.push(format!(
        "Coverage: {} active harness conversations, {} Turns, {} assignments; {} gaps{gap_suffix}",
        val_as_i64(coverage.get("conversations")).unwrap_or(0),
        fmt_commas_i64(val_as_i64(coverage.get("turns")).unwrap_or(0)),
        val_as_i64(coverage.get("assignments")).unwrap_or(0),
        gaps.len(),
    ));
    lines.join("\n")
}

// ── RPC dispatch ─────────────────────────────────────────────────────────────

fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing string field: {key}")))
}

fn req_i64(payload: &Value, key: &str) -> RpcResult<i64> {
    val_as_i64(payload.get(key))
        .ok_or_else(|| RpcError::value_error(format!("missing integer field: {key}")))
}

fn str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "validate_loopback_origin" => validate_loopback_origin(req_str(payload, "origin")?),
        "slim_tool" => Ok(slim_tool(payload.get("round").unwrap_or(&Value::Null))),
        "resolved_records" => Ok(Value::Array(resolved_records(req_str(payload, "content")?))),
        "slim_turn" => Ok(slim_turn(
            req_str(payload, "conversation_id")?,
            payload.get("turn").unwrap_or(&Value::Null),
        )),
        "slim_attempt" => Ok(slim_attempt(payload.get("attempt").unwrap_or(&Value::Null))),
        "slim_assignment" => Ok(slim_assignment(payload.get("row").unwrap_or(&Value::Null))),
        "slim_tasks_batch" => {
            let empty = Vec::new();
            let batch = payload
                .get("batch")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let rows: Vec<Value> = batch
                .iter()
                .map(|r| {
                    json!({
                        "task": r.get("taskId").cloned().unwrap_or(Value::Null),
                        "turn": r.get("turnId").cloned().unwrap_or(Value::Null),
                        "status": r.get("status").cloned().unwrap_or(Value::Null),
                        "created": r.get("createdAt").cloned().unwrap_or(Value::Null),
                        "completed": r.get("completedAt").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            Ok(Value::Array(rows))
        }
        "slim_approvals" => {
            let empty = Vec::new();
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let rows: Vec<Value> = records
                .iter()
                .map(|r| {
                    json!({
                        "action": r.get("action").cloned().unwrap_or(Value::Null),
                        "status": r.get("status").cloned().unwrap_or(Value::Null),
                        "requested": r.get("requested_at").cloned().unwrap_or(Value::Null),
                        "decided": r.get("decided_at").cloned().unwrap_or(Value::Null),
                        "decidedBy": r.get("decided_by").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            Ok(Value::Array(rows))
        }
        "slim_window" => {
            let cid = req_str(payload, "conversation_id")?;
            let start_ms = req_i64(payload, "start_ms")?;
            let end_ms = req_i64(payload, "end_ms")?;
            let empty = Vec::new();
            let raw_turns = payload
                .get("turns")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let raw_attempts = payload
                .get("attempts")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let mut kept_ids: HashSet<String> = HashSet::new();
            let mut turns_out = Vec::new();
            for t in raw_turns {
                let c = val_as_i64(t.get("createdAt")).unwrap_or(0);
                if start_ms <= c && c < end_ms {
                    if let Some(tid) = t.get("turnId").and_then(Value::as_str) {
                        kept_ids.insert(tid.to_string());
                    }
                    turns_out.push(slim_turn(cid, t));
                }
            }
            let attempts_out: Vec<Value> = raw_attempts
                .iter()
                .filter(|a| {
                    a.get("turnId")
                        .and_then(Value::as_str)
                        .is_some_and(|tid| kept_ids.contains(tid))
                })
                .map(slim_attempt)
                .collect();
            Ok(json!({
                "turns": turns_out,
                "attempts": attempts_out,
                "gap": payload.get("gap").cloned().unwrap_or(Value::Null),
            }))
        }
        "classify_roles" => {
            let empty = Vec::new();
            let convs = payload
                .get("conversations")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let router_cid = payload.get("router_conv_id").and_then(Value::as_str);
            let watchdog_cid = payload.get("watchdog_conv_id").and_then(Value::as_str);
            let start_ms = val_as_i64(payload.get("start_ms")).unwrap_or(0);

            let sources: HashSet<String> = convs
                .iter()
                .filter_map(|c| {
                    c.get("settings")
                        .and_then(|s| s.get("_coordinatorSource"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect();

            let mut meta = Map::new();
            let mut active: Vec<(bool, String)> = Vec::new();
            let mut projects: BTreeSet<String> = BTreeSet::new();

            for c in convs {
                let Some(cid) = c.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let settings = c.get("settings").unwrap_or(&Value::Null);
                let coord_src = settings.get("_coordinatorSource");
                let role = if router_cid == Some(cid) {
                    Some(ROLE_GLOBAL_ROUTER)
                } else if watchdog_cid == Some(cid) {
                    Some(ROLE_WATCHDOG)
                } else if is_truthy(coord_src) {
                    Some(ROLE_WORKER)
                } else if sources.contains(cid) || cid.starts_with("coordinator-") {
                    Some(ROLE_PROJECT_ROUTER)
                } else {
                    None
                };
                let Some(role) = role else {
                    continue;
                };
                let updated = val_as_i64(c.get("updatedAt")).unwrap_or(0);
                if updated >= start_ms {
                    active.push((role == ROLE_WORKER, cid.to_string()));
                }
                let proj = settings.get("projectPath").cloned().unwrap_or(Value::Null);
                if (role == ROLE_GLOBAL_ROUTER || role == ROLE_PROJECT_ROUTER)
                    && proj.as_str().is_some_and(|s| !s.is_empty())
                {
                    projects.insert(proj.as_str().unwrap().to_string());
                }
                meta.insert(
                    cid.to_string(),
                    json!({
                        "role": role,
                        "created": c.get("createdAt").cloned().unwrap_or(Value::Null),
                        "updated": c.get("updatedAt").cloned().unwrap_or(Value::Null),
                        "title": truncate_chars(&val_as_str_or_empty(c.get("title")), 160),
                        "source": coord_src.cloned().unwrap_or(Value::Null),
                        "project": proj,
                    }),
                );
            }
            active.sort();
            Ok(json!({
                "meta": Value::Object(meta),
                "active": active.into_iter().map(|(_, cid)| cid).collect::<Vec<_>>(),
                "projects": projects.into_iter().collect::<Vec<_>>(),
            }))
        }
        "local_day" => Ok(Value::String(local_day(req_i64(payload, "ms")?))),
        "window_days" => Ok(json!(window_days(
            req_i64(payload, "start_ms")?,
            req_i64(payload, "end_ms")?,
        ))),
        "percentile" => {
            let vals: Vec<f64> = payload
                .get("values")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            let frac = val_as_f64(payload.get("fraction"))
                .ok_or_else(|| RpcError::value_error("missing fraction"))?;
            Ok(json!(percentile(&vals, frac)))
        }
        "first_sentence" => Ok(Value::String(first_sentence(req_str(payload, "text")?))),
        "classify_owner_message" => {
            let text = req_str(payload, "text")?;
            let after_failure = payload
                .get("after_failure")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let after_stop = payload
                .get("after_stop")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let after_question = payload
                .get("after_question")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let earlier = str_vec(payload, "earlier");
            Ok(Value::String(
                classify_owner_message(text, after_failure, after_stop, after_question, &earlier)
                    .to_string(),
            ))
        }
        "owner_interventions" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            Ok(owner_interventions(ev, &days))
        }
        "owner_needed_share" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            Ok(owner_needed_share(ev, &days))
        }
        "worker_starts" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            Ok(worker_starts(ev, &days))
        }
        "mttr" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            Ok(mttr(ev, &days))
        }
        "throughput" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            Ok(throughput(ev, &days))
        }
        "cost" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            let completed = req_i64(payload, "completed")?.max(0) as usize;
            Ok(cost(ev, &days, completed))
        }
        "router_outages" => {
            let empty_vec = Vec::new();
            let empty_map = Map::new();
            let turns_arr = payload
                .get("model_turns")
                .and_then(Value::as_array)
                .unwrap_or(&empty_vec);
            let turns_refs: Vec<&Value> = turns_arr.iter().collect();
            let att_obj = payload
                .get("attempts")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let att_refs: HashMap<String, &Value> =
                att_obj.iter().map(|(k, v)| (k.clone(), v)).collect();
            let end = req_i64(payload, "end")?;
            let intervals = router_outages(&turns_refs, &att_refs, end);
            Ok(json!(intervals
                .into_iter()
                .map(|(a, b)| json!([a, b]))
                .collect::<Vec<_>>()))
        }
        "availability" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            let days = str_vec(payload, "days");
            Ok(availability(ev, &days))
        }
        "compute" => {
            let ev = payload
                .get("evidence")
                .ok_or_else(|| RpcError::value_error("missing evidence"))?;
            Ok(compute(ev))
        }
        "render" => {
            let metrics = payload
                .get("metrics")
                .ok_or_else(|| RpcError::value_error("missing metrics"))?;
            Ok(Value::String(render(metrics)))
        }
        "merge_evidence" => {
            let empty = Vec::new();
            let docs = payload
                .get("documents")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            merge_evidence(docs)
        }
        "merge_evidence_files" => {
            let paths = str_vec(payload, "paths");
            let mut docs = Vec::with_capacity(paths.len());
            for p in paths {
                let raw = fs::read_to_string(&p)
                    .map_err(|e| RpcError::os_error(format!("failed reading {p}: {e}")))?;
                let val: Value = serde_json::from_str(&raw)
                    .map_err(|e| RpcError::value_error(format!("invalid JSON in {p}: {e}")))?;
                docs.push(val);
            }
            merge_evidence(&docs)
        }
        "write_private" => {
            let path = Path::new(req_str(payload, "path")?);
            let text = req_str(payload, "text")?;
            write_private(path, text)?;
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.harness_metrics op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_message_classification_matches_all_21_cases() {
        type Case<'a> = (&'a str, bool, bool, bool, &'a [&'a str], &'a str);
        let cases: &[Case<'_>] = &[
            ("开", false, false, false, &[], "approve"),
            ("删除", false, false, false, &[], "approve"),
            ("可以，开始吧", false, false, false, &[], "approve"),
            ("用方案B", false, false, true, &[], "approve"),
            (
                "这个负责人又挂了，你自己修复一下。然后继续推进。",
                false,
                false,
                false,
                &[],
                "recover",
            ),
            ("随便说点什么", true, false, false, &[], "recover"),
            (
                "不对，应该先跑基准再改代码。",
                false,
                false,
                false,
                &[],
                "correct",
            ),
            ("换个思路", false, true, false, &[], "correct"),
            (
                "Why did you skip the tests?",
                false,
                false,
                false,
                &[],
                "correct",
            ),
            ("我说过了，先发报告。", false, false, false, &[], "repeat"),
            (
                "把周报发给我看看吧",
                false,
                false,
                false,
                &["把周报发给我看看"],
                "repeat",
            ),
            (
                "我想做一篇论文，方向是高效的知识注入。不要用太多算力，也别重复别人的工作。",
                false,
                false,
                false,
                &[],
                "new",
            ),
            ("是不是可以并行跑？", false, false, false, &[], "new"),
            (
                "Please download the markdown report",
                false,
                false,
                false,
                &[],
                "new",
            ),
            ("A", false, false, false, &[], "approve"),
            (
                "行，那你把待办事项都推进一下吧。",
                false,
                false,
                false,
                &[],
                "approve",
            ),
            (
                "我先去申请账号。安卓这个你定就好",
                false,
                false,
                false,
                &[],
                "approve",
            ),
            (
                "你别管署名了。先跑起来",
                false,
                false,
                false,
                &[],
                "correct",
            ),
            ("那你要优化这个机制啊", false, false, false, &[], "correct"),
            ("这个进度推进得太慢了。", false, false, false, &[], "repeat"),
            (
                "你看到的解析结果对不对？我不清楚够不够稳",
                false,
                false,
                false,
                &[],
                "new",
            ),
        ];
        for &(text, af, as_, aq, earlier, expected) in cases {
            let earlier_vec: Vec<String> = earlier.iter().map(|s| (*s).to_string()).collect();
            let got = classify_owner_message(text, af, as_, aq, &earlier_vec);
            assert_eq!(got, expected, "text={text:?}");
        }
    }

    #[test]
    fn sequence_matcher_ratio_exact() {
        let r = sequence_matcher_ratio("把周报发给我看看吧", "把周报发给我看看");
        assert!((r - 16.0 / 17.0).abs() < 1e-12);
        assert_eq!(sequence_matcher_ratio("", ""), 1.0);
        assert_eq!(sequence_matcher_ratio("abc", "def"), 0.0);
    }

    #[test]
    fn loopback_origin_validation() {
        for bad in [
            "http://10.0.0.1:15000",
            "https://127.0.0.1:15000",
            "http://127.0.0.1:15000/api",
            "http://localhost:15000",
        ] {
            let err = validate_loopback_origin(bad).unwrap_err();
            assert_eq!(err.error_type, "APIError", "origin={bad}");
        }
        let ok = validate_loopback_origin("http://127.0.0.1:15000").unwrap();
        assert_eq!(ok["host"], "127.0.0.1");
        assert_eq!(ok["port"], 15000);
    }

    #[test]
    fn router_outages_tracks_service_gaps() {
        let h = 3_600_000i64;
        let t1 = json!({"turn": "long", "created": 0, "status": "interrupted", "updated": 7 * h, "tools": [{"name": "x"}]});
        let t2 = json!({"turn": "queued", "created": h, "status": "failed", "updated": 8 * h});
        let t3 = json!({"turn": "fail", "created": 9 * h, "status": "failed", "updated": 9 * h + 60_000});
        let t4 = json!({"turn": "ok", "created": 10 * h, "status": "completed", "updated": 11 * h, "tools": [{"name": "x"}]});
        let t5 = json!({"turn": "quick", "created": 12 * h, "status": "failed", "updated": 12 * h + 60_000});
        let a_queued = json!({"started": 7 * h + 5 * 60_000});
        let a_ok = json!({"started": 10 * h + 30 * 60_000});
        let attempts =
            HashMap::from([("queued".to_string(), &a_queued), ("ok".to_string(), &a_ok)]);
        let res = router_outages(&[&t1, &t2, &t3, &t4, &t5], &attempts, 24 * h);
        assert_eq!(res, vec![(7 * h, 10 * h + 30 * 60_000), (12 * h, 24 * h)]);
    }

    #[test]
    fn resolved_records_parses_truncated_summary() {
        let truncated = format!(
            "summary:\n{{\"resolved\":[{{\"createdAt\":1700000000000,\"resolvedAt\":1700003600000,\"signalId\":\"{}\",\"source\":\"turn\",\"state\"",
            "b".repeat(32)
        );
        let recs = resolved_records(&truncated);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0]["signalId"], "b".repeat(32));
        assert_eq!(recs[0]["source"], "turn");
        assert_eq!(recs[0]["createdAt"], 1700000000000i64);
        assert_eq!(recs[0]["resolvedAt"], 1700003600000i64);
    }

    #[test]
    fn fmt_helpers_format_commas_and_units() {
        assert_eq!(fmt_val(Some(&json!(1234.567)), "$"), "$1,234.57");
        assert_eq!(fmt_val(Some(&json!(0.995)), "%"), "99.5%");
        assert_eq!(fmt_val(Some(&json!(3600.0)), "s"), "3,600 s");
        assert_eq!(fmt_val(None, "n"), "n/a");
    }
}
