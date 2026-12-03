//! Pure-Rust Turn Trace span fold, disjoint timing ledger, status history
//! ledger, and full trace fold engine.
//!
//! Direct port of `lib/tasks_pkg/turn_trace_spans.py`,
//! `lib/tasks_pkg/turn_trace_ledger.py`, and the pure fold/accounting domain
//! of `lib/tasks_pkg/turn_trace.py`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};

const TRACE_CONTRACT_VERSION: i64 = 1;
const TRACE_MAX_STATUS_ENTRIES: usize = 128;
const TRACE_COVERAGE_EVENT_READ_FAILED: &str = "event-read-failed";

const PHASE_WAITING_MODEL: &str = "waiting_model";
const PHASE_RETRYING: &str = "retrying";
const PHASE_EXECUTOR_QUEUED: &str = "executor_queued";
const PHASE_COMPACTING: &str = "compacting";
const PHASE_LLM_THINKING: &str = "llm_thinking";
const PHASE_STREAM_STALLED: &str = "stream_stalled";
const PHASE_TOOL_EXEC: &str = "tool_exec";
const PHASE_WORKING: &str = "working";
const PHASE_TODO_CONTINUATION: &str = "todo_continuation";
const PHASE_INTENT_STALL_NUDGE: &str = "intent_stall_nudge";
const PHASE_TOOL_HISTORY_RESTORED: &str = "tool_history_restored";
const PHASE_TOOL_AUTHORITY: &str = "tool_authority";

const BUCKET_PRIORITY: &[(&str, &str)] = &[
    ("admission_wait", "waitMs"),
    ("approval_wait", "approvalWaitMs"),
    ("compaction", "compactionMs"),
    ("retry_wait", "waitMs"),
    ("spawn_wait", "waitMs"),
    ("tool", "toolMs"),
    ("round_prep", "orchestrationMs"),
    ("round_settle", "orchestrationMs"),
    ("llm", "llmMs"),
    ("llm_ttft", "llmMs"),
    ("flow_step", "flowStepMs"),
    ("startup", "orchestrationMs"),
    ("finalize", "orchestrationMs"),
];

const WAIT_SPLIT_FIELDS: &[(&str, &str)] = &[
    ("admission_wait", "admissionWaitMs"),
    ("retry_wait", "retryWaitMs"),
    ("spawn_wait", "spawnWaitMs"),
];

const ORCHESTRATION_SPLIT_FIELDS: &[(&str, &str)] = &[
    ("startup", "startupMs"),
    ("round_prep", "roundPrepMs"),
    ("round_settle", "roundSettleMs"),
    ("finalize", "finalizeMs"),
];

const ROUND_AGGREGATE_COLUMNS: &[&str] = &[
    "round",
    "startMs",
    "totalMs",
    "llmMs",
    "toolMs",
    "waitMs",
    "approvalWaitMs",
    "compactionMs",
    "roundPrepMs",
    "roundSettleMs",
    "unattributedMs",
    "requests",
    "tools",
    "requestEvidence",
];

fn is_flow_event_type(event_type: &str) -> bool {
    event_type.starts_with("flow_") || event_type.starts_with("endpoint_")
}

fn is_terminal_type(event_type: &str) -> bool {
    matches!(event_type, "done" | "error" | "aborted" | "interrupted")
}

fn is_status_clear_type(event_type: &str) -> bool {
    event_type == "delta" || is_terminal_type(event_type)
}

fn is_startup_end_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "round_start"
            | "step_start"
            | "model_request_start"
            | "tool_start"
            | "done"
            | "error"
            | "aborted"
            | "interrupted"
    )
}

fn default_phase_trace_rule() -> HashMap<String, String> {
    [
        (PHASE_WAITING_MODEL, "ttft"),
        (PHASE_RETRYING, "retry_wait"),
        (PHASE_EXECUTOR_QUEUED, "startup"),
        (PHASE_COMPACTING, "compaction"),
        (PHASE_LLM_THINKING, "covered"),
        (PHASE_STREAM_STALLED, "covered"),
        (PHASE_TOOL_EXEC, "covered"),
        (PHASE_WORKING, "startup"),
        (PHASE_TODO_CONTINUATION, "ignore"),
        (PHASE_INTENT_STALL_NUDGE, "ignore"),
        (PHASE_TOOL_HISTORY_RESTORED, "ignore"),
        (PHASE_TOOL_AUTHORITY, "ignore"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn default_kind_budgets_ms() -> HashMap<String, Option<i64>> {
    [
        ("llm", None),
        ("llm_ttft", None),
        ("retry_wait", None),
        ("approval_wait", None),
        ("compaction", Some(120_000)),
        ("spawn_wait", Some(10_000)),
        ("admission_wait", None),
        ("flow_step", None),
        ("startup", None),
        ("round_prep", None),
        ("round_settle", None),
        ("finalize", None),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn default_tool_budgets_ms() -> HashMap<String, Option<i64>> {
    [
        ("read_files", Some(5_000)),
        ("write_file", Some(2_000)),
        ("edit_file", Some(2_000)),
        ("apply_diff", Some(2_000)),
        ("apply_diffs", Some(2_000)),
        ("insert_content", Some(2_000)),
        ("insert_contents", Some(2_000)),
        ("search_files", Some(20_000)),
        ("grep_search", Some(20_000)),
        ("find_files", Some(10_000)),
        ("glob_search", Some(10_000)),
        ("list_dir", Some(5_000)),
        ("web_search", Some(60_000)),
        ("fetch_url", Some(60_000)),
        ("run_command", None),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn default_startup_stages() -> HashMap<String, String> {
    [
        ("stream.phase.workerStarting", "worker_start"),
        ("stream.phase.workspacePreparing", "workspace"),
        ("translationWait.turn", "translation"),
        ("stream.phase.startupConfig", "config"),
        ("stream.phase.startupTools", "tools"),
        ("stream.phase.startupContext", "context"),
        ("stream.phase.vuInjectContext", "context"),
        ("stream.phase.vuContextReady", "handoff"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn default_span_overlap_close_types() -> HashSet<String> {
    [
        "phase",
        "delta",
        "tool_start",
        "round_start",
        "round_end",
        "model_request_start",
        "compaction_done",
        "step_start",
        "step_complete",
        "done",
        "error",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn bounded_trace_text(val: Option<&Value>, maximum: usize) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => truncate_chars(s, maximum),
        Some(other) => truncate_chars(&value_to_py_str(other), maximum),
    }
}

fn val_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn as_strict_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        _ => None,
    }
}

fn as_int_like(val: Option<&Value>) -> Option<i64> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_f64_nonbool(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64(),
        _ => None,
    }
}

pub fn safe_nonnegative_int(val: Option<&Value>, default: i64) -> i64 {
    let fallback = default.max(0);
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => 0,
        Some(Value::Bool(true)) => 1,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.max(0)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX).max(0)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f.trunc() as i64).max(0)
                } else {
                    fallback
                }
            } else {
                fallback
            }
        }
        Some(Value::String(s)) => {
            if s.is_empty() {
                0
            } else if let Ok(i) = s.trim().parse::<i64>() {
                i.max(0)
            } else {
                fallback
            }
        }
        _ => fallback,
    }
}

pub fn safe_seconds_to_ms(val: Option<&Value>, default: f64) -> i64 {
    let def_ms = (default * 1000.0).round_ties_even() as i64;
    let parsed = match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Some(0.0),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            if s.is_empty() {
                Some(0.0)
            } else {
                s.trim().parse::<f64>().ok()
            }
        }
        _ => None,
    };
    match parsed {
        Some(f) if f.is_finite() => ((f * 1000.0).round_ties_even() as i64).max(0),
        _ => def_ms.max(0),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn make_span_value(
    span_id: &str,
    parent: Option<&str>,
    depth: i64,
    kind: &str,
    name: &str,
    t_start: Option<i64>,
    status: &str,
    attrs: Map<String, Value>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("spanId".to_string(), Value::String(span_id.to_string()));
    obj.insert(
        "parent".to_string(),
        match parent {
            Some(p) => Value::String(p.to_string()),
            None => Value::Null,
        },
    );
    obj.insert("depth".to_string(), Value::from(depth));
    obj.insert("kind".to_string(), Value::String(kind.to_string()));
    obj.insert("name".to_string(), Value::String(name.to_string()));
    obj.insert(
        "tStart".to_string(),
        match t_start {
            Some(t) => Value::from(t),
            None => Value::Null,
        },
    );
    obj.insert("tEnd".to_string(), Value::Null);
    obj.insert("status".to_string(), Value::String(status.to_string()));
    obj.insert("attrs".to_string(), Value::Object(attrs));
    Value::Object(obj)
}

pub fn close_span_value(span: &mut Value, t_end: Option<i64>, status: Option<&str>) {
    if let Some(obj) = span.as_object_mut() {
        if obj.get("tEnd").is_none_or(Value::is_null) {
            obj.insert(
                "tEnd".to_string(),
                match t_end {
                    Some(t) => Value::from(t),
                    None => Value::Null,
                },
            );
        }
        if let Some(st) = status {
            if !st.is_empty() {
                obj.insert("status".to_string(), Value::String(st.to_string()));
            }
        }
    }
}

fn span_elapsed(span: &Value) -> Option<i64> {
    let a = as_int_like(span.get("tStart"))?;
    let b = as_int_like(span.get("tEnd"))?;
    Some((b - a).max(0))
}

fn span_t_start(span: &Value) -> Option<i64> {
    as_int_like(span.get("tStart"))
}

fn span_t_end(span: &Value) -> Option<i64> {
    as_int_like(span.get("tEnd"))
}

fn span_id_of(span: &Value) -> String {
    span.get("spanId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn span_kind_of(span: &Value) -> String {
    span.get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn span_attr_str(span: &Value, key: &str) -> String {
    span.get("attrs")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn apply_budget_with_tables(
    span: &mut Value,
    tool_budgets: &HashMap<String, Option<i64>>,
    kind_budgets: &HashMap<String, Option<i64>>,
) {
    let kind = span_kind_of(span);
    let budget = if kind == "tool" {
        let tool = span_attr_str(span, "toolName");
        match tool_budgets.get(&tool) {
            Some(b) => *b,
            None => return,
        }
    } else {
        match kind_budgets.get(&kind) {
            Some(b) => *b,
            None => return,
        }
    };
    let Some(budget_ms) = budget else {
        return;
    };
    if let Some(obj) = span.as_object_mut() {
        obj.insert("budgetMs".to_string(), Value::from(budget_ms));
    }
    if let Some(elapsed) = span_elapsed(span) {
        if elapsed > budget_ms {
            if let Some(obj) = span.as_object_mut() {
                obj.insert("overBudget".to_string(), Value::Bool(true));
            }
        }
    }
}

pub fn annotate_failed_attempt(
    span: &mut Value,
    status_code: Option<&Value>,
    detail_key: &str,
    error_kind: &str,
) {
    if let Some(attrs) = span.get_mut("attrs").and_then(Value::as_object_mut) {
        if let Some(code) = as_strict_int(status_code) {
            if code > 0 && attrs.get("statusCode").is_none_or(Value::is_null) {
                attrs.insert("statusCode".to_string(), Value::from(code));
            }
        }
        if !detail_key.is_empty() && !is_truthy(attrs.get("detailKey")) {
            attrs.insert(
                "detailKey".to_string(),
                Value::String(truncate_chars(detail_key, 160)),
            );
        }
        if !error_kind.is_empty() && !is_truthy(attrs.get("errorKind")) {
            attrs.insert(
                "errorKind".to_string(),
                Value::String(truncate_chars(error_kind, 160)),
            );
        }
    }
}

/// Pure bounded-priority timing ledger (`turn_trace_ledger.py`).
pub fn disjoint_summary(
    spans: &[Value],
    t0: i64,
    t1: i64,
    priorities: &[(&str, &str)],
) -> Map<String, Value> {
    let mut rank: HashMap<&str, usize> = HashMap::with_capacity(priorities.len());
    for (idx, (kind, _)) in priorities.iter().enumerate() {
        rank.insert(*kind, idx);
    }
    let mut edges: Vec<(i64, usize, i32)> = Vec::with_capacity(spans.len() * 2);
    for span in spans {
        let kind = match span.get("kind").and_then(Value::as_str) {
            Some(k) => k,
            None => continue,
        };
        let Some(&index) = rank.get(kind) else {
            continue;
        };
        let (Some(raw_a), Some(raw_b)) = (span_t_start(span), span_t_end(span)) else {
            continue;
        };
        let a = t0.max(raw_a);
        let b = t1.min(raw_b);
        if b > a {
            edges.push((a, index, 1));
            edges.push((b, index, -1));
        }
    }
    edges.sort_unstable();
    let mut active = vec![0i32; priorities.len()];
    let mut totals: HashMap<&str, i64> = HashMap::new();
    for (_, bucket) in priorities {
        totals.entry(*bucket).or_insert(0);
    }
    let mut cursor = t0;
    for (timestamp, index, delta) in edges {
        if timestamp > cursor {
            for (priority, &count) in active.iter().enumerate() {
                if count != 0 {
                    *totals.entry(priorities[priority].1).or_insert(0) += timestamp - cursor;
                    break;
                }
            }
            cursor = timestamp;
        }
        active[index] += delta;
    }
    let attributed: i64 = totals.values().sum();
    let unattributed = (t1 - t0 - attributed).max(0);
    let mut out = Map::new();
    for (_, bucket) in priorities {
        if !out.contains_key(*bucket) {
            out.insert(
                (*bucket).to_string(),
                Value::from(*totals.get(*bucket).unwrap_or(&0)),
            );
        }
    }
    out.insert("unattributedMs".to_string(), Value::from(unattributed));
    out
}

pub fn disjoint_attribution(spans: &[Value], t0: i64, t1: i64) -> Map<String, Value> {
    let kind_priorities: Vec<(&str, &str)> =
        BUCKET_PRIORITY.iter().map(|(k, _)| (*k, *k)).collect();
    disjoint_summary(spans, t0, t1, &kind_priorities)
}

pub fn disjoint_summary_from_attribution(
    spans: &[Value],
    t0: i64,
    t1: i64,
    attribution: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let owned_attr;
    let attr = match attribution {
        Some(a) => a,
        None => {
            owned_attr = disjoint_attribution(spans, t0, t1);
            &owned_attr
        }
    };
    let mut summary = Map::new();
    for &(_, bucket) in BUCKET_PRIORITY {
        if !summary.contains_key(bucket) {
            summary.insert(bucket.to_string(), Value::from(0i64));
        }
    }
    for &(kind, bucket) in BUCKET_PRIORITY {
        let cur = summary.get(bucket).and_then(Value::as_i64).unwrap_or(0);
        let add = attr.get(kind).and_then(Value::as_i64).unwrap_or(0);
        summary.insert(bucket.to_string(), Value::from(cur + add));
    }
    summary.insert(
        "unattributedMs".to_string(),
        Value::from(
            attr.get("unattributedMs")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
    );
    for &(kind, field) in WAIT_SPLIT_FIELDS
        .iter()
        .chain(ORCHESTRATION_SPLIT_FIELDS.iter())
    {
        summary.insert(
            field.to_string(),
            Value::from(attr.get(kind).and_then(Value::as_i64).unwrap_or(0)),
        );
    }
    summary
}

pub fn union_length(intervals: &[(Option<i64>, Option<i64>)]) -> i64 {
    let mut iv: Vec<(i64, i64)> = intervals
        .iter()
        .filter_map(|&(a, b)| match (a, b) {
            (Some(s), Some(e)) if e > s => Some((s, e)),
            _ => None,
        })
        .collect();
    iv.sort_unstable();
    let mut total = 0i64;
    let mut cur: Option<(i64, i64)> = None;
    for (a, b) in iv {
        match cur {
            None => cur = Some((a, b)),
            Some((ca, cb)) if a <= cb => cur = Some((ca, cb.max(b))),
            Some((ca, cb)) => {
                total += cb - ca;
                cur = Some((a, b));
            }
        }
    }
    if let Some((ca, cb)) = cur {
        total += cb - ca;
    }
    total
}

pub fn first_token_summary(spans: &[Value]) -> (i64, i64) {
    let mut ttft_intervals = Vec::new();
    let mut failed_intervals = Vec::new();
    for span in spans {
        if span_kind_of(span) != "llm_ttft" {
            continue;
        }
        let attrs = span.get("attrs");
        let failed = is_truthy(attrs.and_then(|a| a.get("failedAttempt")));
        let unobserved = is_truthy(attrs.and_then(|a| a.get("firstTokenUnobserved")));
        let pair = (span_t_start(span), span_t_end(span));
        if !failed && !unobserved {
            ttft_intervals.push(pair);
        }
        if failed {
            failed_intervals.push(pair);
        }
    }
    (
        union_length(&ttft_intervals),
        union_length(&failed_intervals),
    )
}

pub fn trace_gaps(spans: &[Value], t0: i64, t1: i64) -> Vec<Value> {
    let mut covered: Vec<(i64, i64)> = Vec::new();
    for span in spans {
        let kind = span_kind_of(span);
        if kind == "turn" || kind == "round" {
            continue;
        }
        if let (Some(raw_a), Some(raw_b)) = (span_t_start(span), span_t_end(span)) {
            if raw_b > raw_a {
                let a = raw_a.max(t0);
                let b = raw_b.min(t1);
                if b > a {
                    covered.push((a, b));
                }
            }
        }
    }
    covered.sort_unstable();
    let mut gaps: Vec<(i64, i64)> = Vec::new();
    let mut cursor = t0;
    for (a, b) in covered {
        if a > cursor {
            gaps.push((cursor, a));
        }
        cursor = cursor.max(b);
    }
    if t1 > cursor {
        gaps.push((cursor, t1));
    }
    gaps.into_iter()
        .filter(|(s, e)| e - s >= 1)
        .map(|(s, e)| json!({"tStart": s, "tEnd": e}))
        .collect()
}

pub fn round_aggregates(spans: &[Value], t0: i64, t_end: i64) -> Value {
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(spans.len());
    for (idx, span) in spans.iter().enumerate() {
        by_id.insert(span_id_of(span), idx);
    }
    let mut round_indices: Vec<usize> = spans
        .iter()
        .enumerate()
        .filter(|(_, s)| span_kind_of(s) == "round" && span_t_start(s).is_some())
        .map(|(i, _)| i)
        .collect();
    round_indices.sort_by_key(|&i| span_t_start(&spans[i]).unwrap_or(0));

    let mut owned: HashMap<String, Vec<Value>> = HashMap::new();
    for &ri in &round_indices {
        owned.insert(span_id_of(&spans[ri]), Vec::new());
    }
    for span in spans {
        let kind = span_kind_of(span);
        if kind == "round" || kind == "turn" {
            continue;
        }
        let mut parent = span.get("parent").and_then(Value::as_str).map(String::from);
        let mut hops = 0usize;
        while let Some(ref p) = parent {
            if hops > spans.len() {
                break;
            }
            hops += 1;
            if let Some(&pidx) = by_id.get(p) {
                let pkind = span_kind_of(&spans[pidx]);
                if pkind == "round" || pkind == "turn" {
                    break;
                }
                parent = spans[pidx]
                    .get("parent")
                    .and_then(Value::as_str)
                    .map(String::from);
            } else {
                break;
            }
        }
        if let Some(p) = parent {
            if let Some(list) = owned.get_mut(&p) {
                list.push(span.clone());
            }
        }
    }

    let mut rows: Vec<Value> = Vec::with_capacity(round_indices.len());
    for (idx, &ri) in round_indices.iter().enumerate() {
        let rnd = &spans[ri];
        let start = span_t_start(rnd).unwrap_or(t0);
        let mut end = if idx + 1 < round_indices.len() {
            span_t_start(&spans[round_indices[idx + 1]]).unwrap_or(t_end)
        } else {
            let rnd_end = span_t_end(rnd).filter(|&v| v != 0).unwrap_or(t_end);
            rnd_end.max(start)
        };
        end = start.max(end.min(t_end));
        let rnd_id = span_id_of(rnd);
        let children = owned.get(&rnd_id).map(Vec::as_slice).unwrap_or(&[]);
        let kinds = disjoint_attribution(children, start, end);
        let g = |k: &str| kinds.get(k).and_then(Value::as_i64).unwrap_or(0);
        let logical_reqs = children
            .iter()
            .filter(|s| span_kind_of(s) == "llm" && span_attr_str(s, "requestLevel") == "logical")
            .count() as i64;
        let tool_cnt = children
            .iter()
            .filter(|s| span_kind_of(s) == "tool")
            .count() as i64;
        rows.push(json!([
            span_attr_str(rnd, "roundKey"),
            start - t0,
            end - start,
            g("llm") + g("llm_ttft"),
            g("tool"),
            g("admission_wait") + g("retry_wait") + g("spawn_wait"),
            g("approval_wait"),
            g("compaction"),
            g("round_prep"),
            g("round_settle"),
            g("unattributedMs"),
            logical_reqs,
            tool_cnt,
            span_attr_str(rnd, "requestEvidence"),
        ]));
    }
    json!({
        "columns": ROUND_AGGREGATE_COLUMNS,
        "rows": rows,
    })
}

pub fn terminal_trace_status(event_type: &str, payload: &Value) -> &'static str {
    if event_type == "error" || is_truthy(payload.get("error")) {
        return "error";
    }
    let finish_reason = payload
        .get("finishReason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(event_type, "aborted" | "interrupted")
        || matches!(finish_reason, "aborted" | "interrupted")
    {
        return "aborted";
    }
    "done"
}

fn status_attention(phase: &str) -> &'static str {
    if phase == PHASE_STREAM_STALLED {
        return "stall";
    }
    if matches!(
        phase,
        PHASE_WAITING_MODEL | PHASE_RETRYING | PHASE_EXECUTOR_QUEUED | PHASE_COMPACTING
    ) {
        return "wait";
    }
    "progress"
}

fn bounded_status_args(val: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(map) = val.and_then(Value::as_object) else {
        return out;
    };
    for (key, child) in map.iter().take(16) {
        let name = truncate_chars(key, 80);
        if name.is_empty() {
            continue;
        }
        match child {
            Value::Bool(_) | Value::Null | Value::Number(_) => {
                out.insert(name, child.clone());
            }
            Value::String(s) => {
                out.insert(name, Value::String(truncate_chars(s, 200)));
            }
            _ => {}
        }
    }
    out
}

fn status_signature(entry: &Value) -> (String, String, String, Value, Value, Value) {
    let phase = entry
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let detail_key = entry
        .get("detailKey")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reason_key = entry
        .get("detailArgs")
        .and_then(|a| a.get("reasonKey"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let attempt = entry.get("attempt").cloned().unwrap_or(Value::Null);
    let status_code = entry.get("statusCode").cloned().unwrap_or(Value::Null);
    let round_num = entry.get("roundNum").cloned().unwrap_or(Value::Null);
    (
        phase,
        detail_key,
        reason_key,
        attempt,
        status_code,
        round_num,
    )
}

fn close_status_history(history: &mut [Value], observed_at_ms: i64, terminal: bool) {
    let Some(current) = history.last_mut().and_then(Value::as_object_mut) else {
        return;
    };
    if !current.get("tEnd").is_none_or(Value::is_null) {
        return;
    }
    let t_start = as_int_like(current.get("tStart")).unwrap_or(0);
    current.insert("tEnd".to_string(), Value::from(t_start.max(observed_at_ms)));
    if !current.contains_key("lastObservedAt") {
        current.insert("lastObservedAt".to_string(), Value::from(t_start));
    }
    if terminal {
        current.insert("terminalBoundary".to_string(), Value::Bool(true));
    }
}

pub fn observe_status_event(
    history: &mut Vec<Value>,
    sequence: &mut i64,
    dropped: &mut i64,
    event: &Value,
    observed_at_ms: i64,
) {
    let Some(ev_map) = event.as_object() else {
        return;
    };
    let event_type = val_str_or_empty(ev_map.get("type"));
    if event_type != "phase"
        && !is_status_clear_type(&event_type)
        && event_type != "compaction_done"
    {
        return;
    }
    if event_type == "phase" {
        let phase = bounded_trace_text(ev_map.get("phase"), 80);
        if phase.is_empty() {
            return;
        }
        let mut entry = Map::new();
        entry.insert("id".to_string(), Value::String(String::new()));
        entry.insert("phase".to_string(), Value::String(phase.clone()));
        entry.insert(
            "attention".to_string(),
            Value::String(status_attention(&phase).to_string()),
        );
        entry.insert("tStart".to_string(), Value::from(observed_at_ms));
        entry.insert("lastObservedAt".to_string(), Value::from(observed_at_ms));
        entry.insert("count".to_string(), Value::from(1i64));
        entry.insert(
            "detail".to_string(),
            Value::String(bounded_trace_text(ev_map.get("detail"), 400)),
        );
        entry.insert(
            "detailKey".to_string(),
            Value::String(bounded_trace_text(ev_map.get("detailKey"), 160)),
        );
        entry.insert(
            "detailArgs".to_string(),
            Value::Object(bounded_status_args(ev_map.get("detailArgs"))),
        );
        for &(source, target, max_len) in &[
            ("model", "model", 160usize),
            ("bucket", "bucket", 80usize),
            ("reason", "reason", 160usize),
        ] {
            let v = bounded_trace_text(ev_map.get(source), max_len);
            if !v.is_empty() {
                entry.insert(target.to_string(), Value::String(v));
            }
        }
        for &(source, target) in &[
            ("attempt", "attempt"),
            ("statusCode", "statusCode"),
            ("roundNum", "roundNum"),
            ("queuePosition", "queuePosition"),
            ("queued", "queued"),
            ("active", "active"),
            ("capacity", "capacity"),
            ("waitSeconds", "waitSeconds"),
        ] {
            if let Some(v) = ev_map.get(source) {
                if v.is_number() {
                    entry.insert(target.to_string(), v.clone());
                }
            }
        }
        let entry_val = Value::Object(entry);
        let should_coalesce = history.last().is_some_and(|cur| {
            cur.get("tEnd").is_none_or(Value::is_null)
                && status_signature(cur) == status_signature(&entry_val)
        });
        if should_coalesce {
            if let Some(cur) = history.last_mut().and_then(Value::as_object_mut) {
                cur.insert("lastObservedAt".to_string(), Value::from(observed_at_ms));
                let cnt = as_int_like(cur.get("count")).unwrap_or(1).max(1) + 1;
                cur.insert("count".to_string(), Value::from(cnt));
                if let Some(entry_map) = entry_val.as_object() {
                    for &k in &[
                        "detail",
                        "detailKey",
                        "detailArgs",
                        "model",
                        "bucket",
                        "reason",
                        "attempt",
                        "statusCode",
                        "roundNum",
                        "queuePosition",
                        "queued",
                        "active",
                        "capacity",
                        "waitSeconds",
                    ] {
                        if let Some(v) = entry_map.get(k) {
                            let is_empty = match v {
                                Value::Null => true,
                                Value::String(s) => s.is_empty(),
                                Value::Object(m) => m.is_empty(),
                                _ => false,
                            };
                            if !is_empty {
                                cur.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                }
            }
            return;
        }
        close_status_history(history, observed_at_ms, false);
        *sequence += 1;
        let mut final_entry = entry_val;
        if let Some(obj) = final_entry.as_object_mut() {
            obj.insert(
                "id".to_string(),
                Value::String(format!("status.{}", *sequence)),
            );
        }
        history.push(final_entry);
        if history.len() > TRACE_MAX_STATUS_ENTRIES {
            let overflow = history.len() - TRACE_MAX_STATUS_ENTRIES;
            history.drain(..overflow);
            *dropped += overflow as i64;
        }
        return;
    }
    if event_type == "compaction_done" {
        if history
            .last()
            .and_then(|e| e.get("phase"))
            .and_then(Value::as_str)
            == Some(PHASE_COMPACTING)
        {
            close_status_history(history, observed_at_ms, false);
        }
        return;
    }
    close_status_history(history, observed_at_ms, is_terminal_type(&event_type));
}

fn fold_status_history(rows: &[Value], settle_ts: i64, running: bool) -> (Vec<Value>, i64) {
    let mut history: Vec<Value> = Vec::new();
    let mut sequence = 0i64;
    let mut dropped = 0i64;
    for row in rows {
        let ev_type = val_str_or_empty(row.get("type"));
        let fallback_payload = json!({"type": ev_type});
        let payload = match row.get("payload") {
            Some(Value::Object(m)) if !m.is_empty() => row.get("payload").unwrap(),
            _ => &fallback_payload,
        };
        let ts = as_int_like(row.get("ts_ms")).unwrap_or(0);
        observe_status_event(&mut history, &mut sequence, &mut dropped, payload, ts);
    }
    if !running
        && history
            .last()
            .is_some_and(|e| e.get("tEnd").is_none_or(Value::is_null))
    {
        close_status_history(&mut history, settle_ts, true);
    }
    (history, dropped.max(0))
}

fn settled_status_history(
    status_history: &[Value],
    status_dropped_count: i64,
    settle_ts: i64,
    running: bool,
) -> (Vec<Value>, i64) {
    let valid: Vec<Value> = status_history
        .iter()
        .filter(|v| v.is_object())
        .cloned()
        .collect();
    let newly_dropped = valid.len().saturating_sub(TRACE_MAX_STATUS_ENTRIES) as i64;
    let mut history: Vec<Value> = if valid.len() > TRACE_MAX_STATUS_ENTRIES {
        valid[valid.len() - TRACE_MAX_STATUS_ENTRIES..].to_vec()
    } else {
        valid
    };
    if !running {
        if let Some(last) = history.last_mut().and_then(Value::as_object_mut) {
            if last.get("tEnd").is_none_or(Value::is_null) {
                last.insert("tEnd".to_string(), Value::from(settle_ts));
                last.insert("terminalBoundary".to_string(), Value::Bool(true));
            }
        }
    }
    (history, status_dropped_count.max(0) + newly_dropped)
}

#[derive(Clone)]
struct TtftOpen {
    span_idx: usize,
    round: Option<String>,
    request: Option<String>,
}

/// Pure-Rust port of `TraceSpanFold` (`lib/tasks_pkg/turn_trace_spans.py`).
pub struct TraceSpanFold {
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub running: bool,
    pub status: String,
    pub flow_seen: bool,
    phase_rules: HashMap<String, String>,
    phase_close_types: HashSet<String>,
    startup_stages: HashMap<String, String>,
    tool_budgets: HashMap<String, Option<i64>>,
    kind_budgets: HashMap<String, Option<i64>>,

    used_span_ids: HashSet<String>,
    span_id_suffixes: HashMap<String, usize>,
    pub spans: Vec<Value>,

    // Arena indices into `self.spans`.
    rounds: HashMap<String, usize>,
    round_llm: HashMap<String, usize>,
    pub round_order: Vec<String>,
    current_round_key: Option<String>,
    last_round_key: Option<String>,
    round_requests: HashMap<String, Vec<usize>>,

    // Open tool spans in insertion order: Vec<(span_id, span_idx)>.
    open_tools: Vec<(String, usize)>,
    open_tools_by_call: HashMap<(String, String), Vec<(String, usize)>>,
    tool_span_occurrences: HashMap<(String, String), usize>,
    tool_approval: HashMap<usize, usize>,
    tool_exec_marked: HashSet<usize>,
    tool_owner_round: HashMap<usize, Option<String>>,
    tool_call_id_is_str: HashSet<usize>,

    open_model_requests: HashMap<String, usize>,
    pending_approval: HashMap<(String, String), Vec<i64>>,
    open_phase_span: Option<usize>,

    ttft_open: Option<TtftOpen>,
    ttft_resume_round: Option<Option<String>>,
    last_failed_ttft: Option<usize>,
    open_logical_request: Option<String>,

    ttft_by_request: HashMap<String, usize>,
    attempts_by_request: HashMap<String, Vec<usize>>,
    single_dispatch_requests: HashSet<String>,

    usage_by_round: HashMap<String, Vec<Value>>,
    usage_orphans: Vec<(String, Value)>,
    pub saw_round_markers: bool,

    open_steps: Vec<(String, usize)>,
    pub saw_step_markers: bool,

    wait_count: usize,
    compact_count: usize,
    flat_tool_count: usize,
    step_count: usize,
    admission_count: usize,

    startup_span: Option<usize>,
    startup_stage: Option<(String, i64)>,
    startup_done: bool,

    settle_from: Option<i64>,
    response_rounds: HashMap<String, Option<(i64, i64)>>,
    pub lost_request_rounds: usize,
}

impl TraceSpanFold {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        t0: i64,
        running: bool,
        status: String,
        t_end_turn: Option<i64>,
        flow_seen: bool,
        phase_rules: HashMap<String, String>,
        phase_close_types: HashSet<String>,
        startup_stages: HashMap<String, String>,
        tool_budgets: HashMap<String, Option<i64>>,
        kind_budgets: HashMap<String, Option<i64>>,
    ) -> Self {
        let mut fold = Self {
            start_ms: t0,
            end_ms: t_end_turn,
            running,
            status: status.clone(),
            flow_seen,
            phase_rules,
            phase_close_types,
            startup_stages,
            tool_budgets,
            kind_budgets,
            used_span_ids: HashSet::new(),
            span_id_suffixes: HashMap::new(),
            spans: Vec::new(),
            rounds: HashMap::new(),
            round_llm: HashMap::new(),
            round_order: Vec::new(),
            current_round_key: None,
            last_round_key: None,
            round_requests: HashMap::new(),
            open_tools: Vec::new(),
            open_tools_by_call: HashMap::new(),
            tool_span_occurrences: HashMap::new(),
            tool_approval: HashMap::new(),
            tool_exec_marked: HashSet::new(),
            tool_owner_round: HashMap::new(),
            tool_call_id_is_str: HashSet::new(),
            open_model_requests: HashMap::new(),
            pending_approval: HashMap::new(),
            open_phase_span: None,
            ttft_open: None,
            ttft_resume_round: None,
            last_failed_ttft: None,
            open_logical_request: None,
            ttft_by_request: HashMap::new(),
            attempts_by_request: HashMap::new(),
            single_dispatch_requests: HashSet::new(),
            usage_by_round: HashMap::new(),
            usage_orphans: Vec::new(),
            saw_round_markers: false,
            open_steps: Vec::new(),
            saw_step_markers: false,
            wait_count: 0,
            compact_count: 0,
            flat_tool_count: 0,
            step_count: 0,
            admission_count: 0,
            startup_span: None,
            startup_stage: None,
            startup_done: false,
            settle_from: None,
            response_rounds: HashMap::new(),
            lost_request_rounds: 0,
        };
        let turn_status = if running { "running" } else { status.as_str() };
        let idx = fold.push_span(
            "turn",
            None,
            0,
            "turn",
            "turn",
            Some(t0),
            turn_status,
            Map::new(),
        );
        if !running {
            close_span_value(&mut fold.spans[idx], t_end_turn, Some(&status));
        }
        fold
    }

    #[allow(clippy::too_many_arguments)]
    fn push_span(
        &mut self,
        span_id: &str,
        parent: Option<&str>,
        depth: i64,
        kind: &str,
        name: &str,
        t_start: Option<i64>,
        status: &str,
        attrs: Map<String, Value>,
    ) -> usize {
        let mut candidate = span_id.to_string();
        let mut suffix = *self.span_id_suffixes.get(span_id).unwrap_or(&1);
        while self.used_span_ids.contains(&candidate) {
            suffix += 1;
            candidate = format!("{span_id}.occ{suffix}");
        }
        self.span_id_suffixes.insert(span_id.to_string(), suffix);
        self.used_span_ids.insert(candidate.clone());
        let sp = make_span_value(
            &candidate, parent, depth, kind, name, t_start, status, attrs,
        );
        let idx = self.spans.len();
        self.spans.push(sp);
        idx
    }

    fn apply_budget(&mut self, idx: usize) {
        apply_budget_with_tables(&mut self.spans[idx], &self.tool_budgets, &self.kind_budgets);
    }

    fn close_tool(
        &mut self,
        idx: usize,
        ts: i64,
        status: &str,
        truncated: bool,
        approval_status: Option<&str>,
        approval_truncated: Option<bool>,
    ) {
        close_span_value(&mut self.spans[idx], Some(ts), Some(status));
        if truncated {
            if let Some(obj) = self.spans[idx].as_object_mut() {
                obj.insert("truncated".to_string(), Value::Bool(true));
            }
        }
        let tool_end = span_t_end(&self.spans[idx]);
        if let Some(&ap_idx) = self.tool_approval.get(&idx) {
            if self.spans[ap_idx].get("tEnd").is_none_or(Value::is_null) {
                close_span_value(
                    &mut self.spans[ap_idx],
                    tool_end,
                    Some(approval_status.unwrap_or(status)),
                );
                let ap_trunc = approval_truncated.unwrap_or(truncated);
                if ap_trunc {
                    if let Some(obj) = self.spans[ap_idx].as_object_mut() {
                        obj.insert("truncated".to_string(), Value::Bool(true));
                    }
                }
                self.apply_budget(ap_idx);
            }
        }
        self.apply_budget(idx);
    }

    fn tool_event_round_key(&self, p: &Value) -> String {
        let rk = match p.get("roundNum") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(v) => value_to_py_str(v),
        };
        if !rk.is_empty() {
            rk
        } else {
            self.current_round_key.clone().unwrap_or_default()
        }
    }

    fn find_open_tool(
        &self,
        round_key: &str,
        call_id: &str,
        require_unapproved: bool,
        require_unmarked: bool,
    ) -> Option<usize> {
        let candidates: Vec<usize> = if !round_key.is_empty() && !call_id.is_empty() {
            self.open_tools_by_call
                .get(&(round_key.to_string(), call_id.to_string()))
                .map(|v| v.iter().map(|(_, idx)| *idx).collect())
                .unwrap_or_default()
        } else {
            self.open_tools.iter().map(|(_, idx)| *idx).collect()
        };
        let mut selected: Option<usize> = None;
        for idx in candidates {
            let span = &self.spans[idx];
            if !round_key.is_empty() && span_attr_str(span, "roundKey") != round_key {
                continue;
            }
            if !call_id.is_empty() {
                let span_cid = span.get("attrs").and_then(|a| a.get("toolCallId"));
                let matches_cid = match span_cid {
                    Some(Value::String(s)) => s == call_id,
                    _ => false,
                };
                if !matches_cid {
                    continue;
                }
            }
            if require_unapproved && self.tool_approval.contains_key(&idx) {
                continue;
            }
            if require_unmarked && self.tool_exec_marked.contains(&idx) {
                continue;
            }
            if !round_key.is_empty() || !call_id.is_empty() {
                return Some(idx);
            }
            if selected.is_some() {
                return None;
            }
            selected = Some(idx);
        }
        selected
    }

    fn remove_open_tool(&mut self, idx: usize) {
        let sid = span_id_of(&self.spans[idx]);
        self.open_tools.retain(|(id, _)| id != &sid);
        if self.tool_call_id_is_str.contains(&idx) {
            let rk = span_attr_str(&self.spans[idx], "roundKey");
            let cid = span_attr_str(&self.spans[idx], "toolCallId");
            let key = (rk, cid);
            if let Some(list) = self.open_tools_by_call.get_mut(&key) {
                list.retain(|(id, _)| id != &sid);
                if list.is_empty() {
                    self.open_tools_by_call.remove(&key);
                }
            }
        }
    }

    fn take_open_tool(&mut self, round_key: &str, call_id: &str) -> Option<usize> {
        let target = self.find_open_tool(round_key, call_id, false, false)?;
        self.remove_open_tool(target);
        Some(target)
    }

    fn latest_tool_span(&self, round_key: &str, call_id: &str) -> Option<usize> {
        if let Some(open) = self.find_open_tool(round_key, call_id, false, false) {
            return Some(open);
        }
        for idx in (0..self.spans.len()).rev() {
            let span = &self.spans[idx];
            if span_kind_of(span) == "tool"
                && span
                    .get("attrs")
                    .and_then(|a| a.get("toolCallId"))
                    .and_then(Value::as_str)
                    == Some(call_id)
                && (round_key.is_empty() || span_attr_str(span, "roundKey") == round_key)
            {
                return Some(idx);
            }
        }
        None
    }

    fn close_phase_span(&mut self, ts: i64, status: &str) {
        if let Some(idx) = self.open_phase_span.take() {
            close_span_value(&mut self.spans[idx], Some(ts), Some(status));
            self.apply_budget(idx);
        }
    }

    fn open_ttft(&mut self, ts: i64, model: &str, attempt: Option<Value>) {
        let parent_rk = self.current_round_key.clone();
        let span_id = match &parent_rk {
            Some(rk) => format!("r{rk}.ttft.{}", self.spans.len()),
            None => format!("ttft.{}", self.spans.len()),
        };
        let (parent_id, depth) = match &parent_rk {
            Some(rk) => {
                let llm_idx = self.round_llm[rk];
                (span_id_of(&self.spans[llm_idx]), 3)
            }
            None => ("turn".to_string(), 1),
        };
        let mut attrs = Map::new();
        attrs.insert("model".to_string(), Value::String(model.to_string()));
        if let Some(att) = attempt {
            if !att.is_null() {
                attrs.insert("attempt".to_string(), att);
            }
        }
        let idx = self.push_span(
            &span_id,
            Some(&parent_id),
            depth,
            "llm_ttft",
            "ttft",
            Some(ts),
            "running",
            attrs,
        );
        let request = self.open_logical_request.clone();
        self.ttft_open = Some(TtftOpen {
            span_idx: idx,
            round: parent_rk,
            request: request.clone(),
        });
        self.ttft_resume_round = None;
        self.last_failed_ttft = None;
        if let Some(req) = request {
            self.ttft_by_request.insert(req, idx);
        }
    }

    fn close_ttft(&mut self, ts: i64, status: &str, unobserved: bool) -> Option<usize> {
        let opened = self.ttft_open.take()?;
        let idx = opened.span_idx;
        close_span_value(&mut self.spans[idx], Some(ts), Some(status));
        if unobserved {
            if let Some(obj) = self.spans[idx].as_object_mut() {
                obj.insert("truncated".to_string(), Value::Bool(true));
                if let Some(attrs) = obj.get_mut("attrs").and_then(Value::as_object_mut) {
                    attrs.insert("firstTokenUnobserved".to_string(), Value::Bool(true));
                }
            }
        }
        self.apply_budget(idx);
        Some(idx)
    }

    fn fail_ttft(
        &mut self,
        ts: i64,
        status: &str,
        status_code: Option<&Value>,
        detail_key: &str,
        error_kind: &str,
    ) {
        let Some(opened) = self.ttft_open.clone() else {
            return;
        };
        let Some(idx) = self.close_ttft(ts, status, false) else {
            return;
        };
        if let Some(attrs) = self.spans[idx]
            .get_mut("attrs")
            .and_then(Value::as_object_mut)
        {
            attrs.insert("failedAttempt".to_string(), Value::Bool(true));
        }
        annotate_failed_attempt(&mut self.spans[idx], status_code, detail_key, error_kind);
        if let Some(req) = &opened.request {
            if self.ttft_by_request.get(req) == Some(&idx) {
                self.ttft_by_request.remove(req);
            }
        }
        self.last_failed_ttft = Some(idx);
        self.ttft_resume_round = Some(opened.round);
    }

    fn attempt_in_flight(&self) -> bool {
        let Some(req) = &self.open_logical_request else {
            return false;
        };
        let Some(attempts) = self.attempts_by_request.get(req) else {
            return false;
        };
        attempts
            .last()
            .is_some_and(|&idx| self.spans[idx].get("tEnd").is_none_or(Value::is_null))
    }

    fn note_retry(&mut self, p: &Value, ts: i64) {
        if self.ttft_open.is_some() {
            if let Some(att) = as_strict_int(p.get("attempt")) {
                if att > 0 && !self.attempt_in_flight() {
                    let dk = val_str_or_empty(p.get("detailKey"));
                    self.fail_ttft(ts, "error", p.get("statusCode"), &dk, "");
                }
            }
            return;
        }
        if let Some(idx) = self.last_failed_ttft {
            let dk = val_str_or_empty(p.get("detailKey"));
            annotate_failed_attempt(&mut self.spans[idx], p.get("statusCode"), &dk, "");
        }
    }

    fn apply_dispatch_first_token(&mut self, usage: &Value) {
        let Some(dispatch) = usage.get("_dispatch").and_then(Value::as_object) else {
            return;
        };
        let measurement = dispatch
            .get("ttft_measurement")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(
            measurement,
            "dispatcher_attempt_to_first_output_callback" | "measured"
        ) {
            return;
        }
        let Some(offset) = as_f64_nonbool(dispatch.get("ttft_ms")) else {
            return;
        };
        if !offset.is_finite() || offset < 0.0 {
            return;
        }
        let request = truncate_chars(&val_str_or_empty(usage.get("request_span_id")), 160);
        let Some(&win_idx) = self.ttft_by_request.get(&request) else {
            return;
        };
        let Some(attempts) = self.attempts_by_request.get(&request) else {
            return;
        };
        let Some(&settled_idx) = attempts.last() else {
            return;
        };
        let Some(win_start) = span_t_start(&self.spans[win_idx]) else {
            return;
        };
        if !self.single_dispatch_requests.contains(&request) {
            return;
        }
        let Some(settled_start) = span_t_start(&self.spans[settled_idx]) else {
            return;
        };
        let mut first_token = settled_start + (offset.round_ties_even() as i64);
        if let Some(b) = span_t_end(&self.spans[settled_idx]) {
            first_token = first_token.min(b);
        }
        let win_end = span_t_end(&self.spans[win_idx]);
        if let Some(b) = win_end {
            first_token = first_token.min(b);
        }
        if first_token < win_start {
            return;
        }
        if self
            .ttft_open
            .as_ref()
            .is_some_and(|o| o.span_idx == win_idx)
        {
            self.ttft_open = None;
        }
        if let Some(obj) = self.spans[win_idx].as_object_mut() {
            let unobserved = obj
                .get_mut("attrs")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.remove("firstTokenUnobserved"))
                .is_some_and(|v| is_truthy(Some(&v)));
            if win_end.is_none() || unobserved || win_end.is_some_and(|we| first_token < we) {
                if let Some(attrs) = obj.get_mut("attrs").and_then(Value::as_object_mut) {
                    attrs.insert(
                        "firstTokenSource".to_string(),
                        Value::String("dispatch".to_string()),
                    );
                }
            }
            obj.insert("tEnd".to_string(), Value::from(first_token));
            obj.insert("status".to_string(), Value::String("done".to_string()));
            obj.remove("truncated");
        }
        self.apply_budget(win_idx);
    }

    fn close_llm(&mut self, round_key: &str, ts: i64, status: &str) {
        if let Some(&llm_idx) = self.round_llm.get(round_key) {
            if self.spans[llm_idx].get("tEnd").is_none_or(Value::is_null) {
                close_span_value(&mut self.spans[llm_idx], Some(ts), Some(status));
                self.apply_budget(llm_idx);
            }
        }
    }

    fn close_round(&mut self, round_key: &str, ts: i64, status: &str) {
        let Some(&rnd_idx) = self.rounds.get(round_key) else {
            return;
        };
        if !self.spans[rnd_idx].get("tEnd").is_none_or(Value::is_null) {
            return;
        }
        if self.ttft_open.as_ref().and_then(|o| o.round.as_deref()) == Some(round_key) {
            self.close_ttft(ts, "unknown", true);
        }
        self.ttft_resume_round = None;
        self.last_failed_ttft = None;
        self.close_llm(round_key, ts, status);

        let to_close_tools: Vec<usize> = self
            .open_tools
            .iter()
            .map(|(_, idx)| *idx)
            .filter(|&idx| span_attr_str(&self.spans[idx], "roundKey") == round_key)
            .collect();
        for tidx in to_close_tools {
            self.close_tool(tidx, ts, "unknown", true, None, None);
            self.remove_open_tool(tidx);
        }

        let to_close_reqs: Vec<(String, usize)> = self
            .open_model_requests
            .iter()
            .filter(|(_, &ridx)| span_attr_str(&self.spans[ridx], "roundKey") == round_key)
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        for (req_id, ridx) in to_close_reqs {
            close_span_value(&mut self.spans[ridx], Some(ts), Some("unknown"));
            if let Some(obj) = self.spans[ridx].as_object_mut() {
                obj.insert("truncated".to_string(), Value::Bool(true));
            }
            self.open_model_requests.remove(&req_id);
        }

        close_span_value(&mut self.spans[rnd_idx], Some(ts), Some(status));
        if self.current_round_key.as_deref() == Some(round_key) {
            self.current_round_key = None;
        }
    }

    fn startup_stage_name(&mut self, event_type: &str, p: &Value) -> Option<String> {
        if event_type == "phase" {
            let ph = val_str_or_empty(p.get("phase"));
            if ph == PHASE_EXECUTOR_QUEUED {
                return Some("executor_queue".to_string());
            }
            if ph == PHASE_WORKING {
                let dk = val_str_or_empty(p.get("detailKey"));
                return self.startup_stages.get(&dk).cloned();
            }
            return None;
        }
        if event_type == "memory_prefetch" {
            let started = p.get("phase").and_then(Value::as_str) == Some("started");
            let reason = val_str_or_empty(p.get("reason"));
            let loaded =
                started || reason.starts_with("no_memories") || reason.starts_with("load_error");
            if loaded {
                if let Some((ref mut stage_name, _)) = self.startup_stage {
                    if stage_name == "context" {
                        *stage_name = "memory_load".to_string();
                    }
                }
            }
            return Some(if started {
                "memory_select".to_string()
            } else {
                "context".to_string()
            });
        }
        None
    }

    fn close_startup_stage(&mut self, ts: i64, status: &str) {
        let Some((name, t_start)) = self.startup_stage.take() else {
            return;
        };
        if ts > t_start {
            let parent_id = self
                .startup_span
                .map(|idx| span_id_of(&self.spans[idx]))
                .unwrap_or_else(|| "startup".to_string());
            let idx = self.push_span(
                &format!("startup.{name}"),
                Some(&parent_id),
                2,
                "startup",
                &name,
                Some(t_start),
                "running",
                Map::new(),
            );
            close_span_value(&mut self.spans[idx], Some(ts), Some(status));
        }
    }

    fn close_startup(&mut self, ts: i64, status: &str) {
        self.close_startup_stage(ts, status);
        if let Some(idx) = self.startup_span {
            close_span_value(&mut self.spans[idx], Some(ts), Some(status));
        }
        self.startup_done = true;
    }

    fn advance_startup(&mut self, event_type: &str, p: &Value, ts: i64) {
        if self.startup_span.is_none() {
            if is_startup_end_type(event_type) && ts <= self.start_ms {
                self.startup_done = true;
                return;
            }
            let idx = self.push_span(
                "startup",
                Some("turn"),
                1,
                "startup",
                "startup",
                Some(self.start_ms),
                "running",
                Map::new(),
            );
            self.startup_span = Some(idx);
            if ts > self.start_ms {
                self.startup_stage = Some(("dispatch".to_string(), self.start_ms));
            }
        }
        if is_startup_end_type(event_type) {
            let st = if is_terminal_type(event_type) {
                self.status.clone()
            } else {
                "done".to_string()
            };
            self.close_startup(ts, &st);
            return;
        }
        if let Some(name) = self.startup_stage_name(event_type, p) {
            let changed = self
                .startup_stage
                .as_ref()
                .is_none_or(|(cur, _)| cur != &name);
            if changed {
                self.close_startup_stage(ts, "done");
                self.startup_stage = Some((name, ts));
            }
        }
    }

    pub fn consume(&mut self, row: &Value) {
        let event_type = val_str_or_empty(row.get("type"));
        let empty = Value::Object(Map::new());
        let payload = row.get("payload").unwrap_or(&empty);
        let ts = as_int_like(row.get("ts_ms")).unwrap_or(0);

        if !self.startup_done {
            self.advance_startup(&event_type, payload, ts);
        }
        if self.open_phase_span.is_some()
            && self.phase_close_types.contains(&event_type)
            && event_type != "phase"
        {
            self.close_phase_span(ts, "done");
        }

        match event_type.as_str() {
            "round_start" => self.on_round_start(payload, ts),
            "round_end" => self.on_round_end(payload, ts),
            "model_request_start" => self.on_model_request_start(payload, ts),
            "model_request_complete" => self.on_model_request_complete(payload, ts),
            "phase" => self.on_phase(payload, ts),
            "delta" => self.on_delta(ts),
            "tool_start" => self.on_tool_start(payload, ts),
            "write_approval_request" => self.on_write_approval_request(payload, ts),
            "tool_progress" => self.on_tool_progress(payload, ts),
            "workspace_admission_wait" => self.on_workspace_admission_wait(payload, ts),
            "tool_result" | "tool_complete" => self.on_tool_result(payload, ts, &event_type),
            "compaction" => self.on_compaction(payload, ts),
            "compaction_done" => self.on_compaction_done(ts),
            "round_usage" => self.on_round_usage(payload, ts),
            "step_start" => self.on_step_start(payload, ts),
            "step_complete" => self.on_step_complete(payload, ts),
            _ if is_flow_event_type(&event_type) => {
                self.flow_seen = true;
            }
            _ => {}
        }
    }

    fn on_round_start(&mut self, p: &Value, ts: i64) {
        self.saw_round_markers = true;
        self.settle_from = None;
        let key = value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null));

        let to_close: Vec<usize> = self
            .open_tools
            .iter()
            .map(|(_, idx)| *idx)
            .filter(|&idx| span_attr_str(&self.spans[idx], "roundKey") != key)
            .collect();
        for tidx in to_close {
            self.close_tool(tidx, ts, "unknown", true, None, None);
            self.remove_open_tool(tidx);
        }

        if let Some(prev_rk) = self.current_round_key.clone() {
            if prev_rk != key {
                if let Some(&prev_idx) = self.rounds.get(&prev_rk) {
                    if self.spans[prev_idx].get("tEnd").is_none_or(Value::is_null) {
                        if let Some(obj) = self.spans[prev_idx].as_object_mut() {
                            obj.insert("truncated".to_string(), Value::Bool(true));
                        }
                    }
                }
                self.close_round(&prev_rk, ts, "unknown");
            }
        }

        self.close_ttft(ts, "unknown", true);
        self.ttft_resume_round = None;
        self.last_failed_ttft = None;

        let mut rnd_attrs = Map::new();
        rnd_attrs.insert("roundKey".to_string(), Value::String(key.clone()));
        let rnd_idx = self.push_span(
            &format!("r{key}"),
            Some("turn"),
            1,
            "round",
            &format!("round {key}"),
            Some(ts),
            "running",
            rnd_attrs,
        );
        let rnd_sid = span_id_of(&self.spans[rnd_idx]);
        let llm_idx = self.push_span(
            &format!("r{key}.llm"),
            Some(&rnd_sid),
            2,
            "llm",
            "llm",
            Some(ts),
            "running",
            Map::new(),
        );
        self.rounds.insert(key.clone(), rnd_idx);
        self.round_llm.insert(key.clone(), llm_idx);
        self.round_order.push(key.clone());
        self.current_round_key = Some(key.clone());
        self.last_round_key = Some(key);
    }

    fn on_round_end(&mut self, p: &Value, ts: i64) {
        self.saw_round_markers = true;
        let key = value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null));
        let reason = val_str_or_empty(p.get("reason"));
        let st = match reason.as_str() {
            "aborted" => "aborted",
            "error" => "error",
            _ => "done",
        };
        self.close_round(&key, ts, st);
        if reason == "tools" && self.rounds.contains_key(&key) {
            self.response_rounds.entry(key).or_insert(None);
        }
        self.settle_from = Some(ts);
    }

    fn on_model_request_start(&mut self, p: &Value, ts: i64) {
        let mut request_id = truncate_chars(&val_str_or_empty(p.get("spanId")), 160);
        if request_id.is_empty() {
            request_id = format!("model.request.{}", self.spans.len());
        }
        let open_round = self.current_round_key.clone();
        let rk = self.tool_event_round_key(p);
        let (mut parent, mut depth) = match &open_round {
            Some(r) if self.round_llm.contains_key(r) => {
                (span_id_of(&self.spans[self.round_llm[r]]), 3i64)
            }
            _ => ("turn".to_string(), 1i64),
        };
        let is_attempt = p.get("requestLevel").and_then(Value::as_str) == Some("provider_attempt");
        let supplied_parent = truncate_chars(&val_str_or_empty(p.get("parentSpanId")), 160);
        if is_attempt && !supplied_parent.is_empty() {
            parent = supplied_parent.clone();
            if let Some(&pidx) = self.open_model_requests.get(&parent) {
                parent = span_id_of(&self.spans[pidx]);
                depth = self.spans[pidx]
                    .get("depth")
                    .and_then(Value::as_i64)
                    .unwrap_or(depth)
                    + 1;
            } else {
                depth += 1;
            }
        }
        if let Some(prior_idx) = self.open_model_requests.remove(&request_id) {
            close_span_value(&mut self.spans[prior_idx], Some(ts), Some("unknown"));
            if let Some(obj) = self.spans[prior_idx].as_object_mut() {
                obj.insert("truncated".to_string(), Value::Bool(true));
            }
        }
        let req_tag = val_str_or_empty(p.get("requestTag"));
        let model = val_str_or_empty(p.get("model"));
        let name = if !req_tag.is_empty() {
            req_tag.clone()
        } else if !model.is_empty() {
            model.clone()
        } else {
            "model request".to_string()
        };
        let req_level = {
            let v = val_str_or_empty(p.get("requestLevel"));
            if v.is_empty() {
                "logical".to_string()
            } else {
                v
            }
        };
        let mut attrs = Map::new();
        attrs.insert("model".to_string(), Value::String(model.clone()));
        attrs.insert(
            "providerId".to_string(),
            Value::String(val_str_or_empty(p.get("providerId"))),
        );
        attrs.insert("requestTag".to_string(), Value::String(req_tag));
        attrs.insert("roundKey".to_string(), Value::String(rk));
        attrs.insert("requestLevel".to_string(), Value::String(req_level));
        if is_attempt {
            attrs.insert("attemptLevel".to_string(), Value::Bool(true));
            attrs.insert(
                "attempt".to_string(),
                p.get("attempt").cloned().unwrap_or(Value::Null),
            );
            attrs.insert(
                "attemptScope".to_string(),
                Value::String(truncate_chars(&val_str_or_empty(p.get("attemptScope")), 80)),
            );
        }
        let req_idx = self.push_span(
            &request_id,
            Some(&parent),
            depth,
            "llm",
            &name,
            Some(ts),
            "running",
            attrs,
        );
        self.open_model_requests.insert(request_id.clone(), req_idx);
        if let Some(ref open_r) = open_round {
            if !is_attempt {
                self.round_requests
                    .entry(open_r.clone())
                    .or_default()
                    .push(req_idx);
            }
        }
        if is_attempt {
            if !supplied_parent.is_empty() {
                self.attempts_by_request
                    .entry(supplied_parent)
                    .or_default()
                    .push(req_idx);
            }
        } else {
            if let Some(ref open_ttft) = self.ttft_open {
                if open_ttft.request.as_deref() != Some(request_id.as_str()) {
                    self.close_ttft(ts, "unknown", true);
                }
            }
            self.open_logical_request = Some(request_id);
        }
        if self.ttft_open.is_none() {
            if let Some(ref resume_round) = self.ttft_resume_round {
                if resume_round == &open_round {
                    let att = if is_attempt {
                        p.get("attempt").cloned()
                    } else {
                        None
                    };
                    self.open_ttft(ts, &model, att);
                }
            }
        }
    }

    fn on_model_request_complete(&mut self, p: &Value, ts: i64) {
        let request_id = truncate_chars(&val_str_or_empty(p.get("spanId")), 160);
        let req_idx = match self.open_model_requests.remove(&request_id) {
            Some(idx) => idx,
            None => {
                let rk = match &self.current_round_key {
                    Some(r) => r.clone(),
                    None => match p.get("roundNum") {
                        None | Some(Value::Null) => String::new(),
                        Some(v) => value_to_py_str(v),
                    },
                };
                let duration_ms = safe_nonnegative_int(p.get("durationMs"), 0);
                let (mut parent, mut depth) = if let Some(&llm_idx) = self.round_llm.get(&rk) {
                    (span_id_of(&self.spans[llm_idx]), 3i64)
                } else {
                    ("turn".to_string(), 1i64)
                };
                let is_attempt =
                    p.get("requestLevel").and_then(Value::as_str) == Some("provider_attempt");
                let supplied_parent = truncate_chars(&val_str_or_empty(p.get("parentSpanId")), 160);
                if is_attempt && !supplied_parent.is_empty() {
                    parent = supplied_parent;
                    if let Some(&pidx) = self.open_model_requests.get(&parent) {
                        parent = span_id_of(&self.spans[pidx]);
                        depth = self.spans[pidx]
                            .get("depth")
                            .and_then(Value::as_i64)
                            .unwrap_or(depth)
                            + 1;
                    } else {
                        depth += 1;
                    }
                }
                let sid = if !request_id.is_empty() {
                    request_id.clone()
                } else {
                    format!("model.request.{}", self.spans.len())
                };
                let req_tag = val_str_or_empty(p.get("requestTag"));
                let model = val_str_or_empty(p.get("model"));
                let name = if !req_tag.is_empty() {
                    req_tag
                } else if !model.is_empty() {
                    model
                } else {
                    "model request".to_string()
                };
                let req_level = {
                    let v = val_str_or_empty(p.get("requestLevel"));
                    if v.is_empty() {
                        "logical".to_string()
                    } else {
                        v
                    }
                };
                let mut attrs = Map::new();
                attrs.insert("roundKey".to_string(), Value::String(rk));
                attrs.insert("requestLevel".to_string(), Value::String(req_level));
                if is_attempt {
                    attrs.insert("attemptLevel".to_string(), Value::Bool(true));
                    attrs.insert(
                        "attempt".to_string(),
                        p.get("attempt").cloned().unwrap_or(Value::Null),
                    );
                    attrs.insert(
                        "attemptScope".to_string(),
                        Value::String(truncate_chars(&val_str_or_empty(p.get("attemptScope")), 80)),
                    );
                }
                self.push_span(
                    &sid,
                    Some(&parent),
                    depth,
                    "llm",
                    &name,
                    Some(self.start_ms.max(ts - duration_ms)),
                    "running",
                    attrs,
                )
            }
        };

        let raw_status = val_str_or_empty(p.get("status")).to_ascii_lowercase();
        let request_status = match raw_status.as_str() {
            "succeeded" => "done",
            "aborted" => "aborted",
            "failed" => "error",
            _ => "unknown",
        };
        if let Some(attrs) = self.spans[req_idx]
            .get_mut("attrs")
            .and_then(Value::as_object_mut)
        {
            attrs.insert(
                "model".to_string(),
                Value::String(val_str_or_empty(p.get("model"))),
            );
            attrs.insert(
                "providerId".to_string(),
                Value::String(val_str_or_empty(p.get("providerId"))),
            );
            attrs.insert(
                "requestTag".to_string(),
                Value::String(val_str_or_empty(p.get("requestTag"))),
            );
            attrs.insert(
                "finishReason".to_string(),
                Value::String(val_str_or_empty(p.get("finishReason"))),
            );
            attrs.insert(
                "errorKind".to_string(),
                Value::String(val_str_or_empty(p.get("errorKind"))),
            );
            attrs.insert(
                "statusCode".to_string(),
                p.get("statusCode").cloned().unwrap_or(Value::Null),
            );
            attrs.insert(
                "routeId".to_string(),
                Value::String(val_str_or_empty(p.get("routeId"))),
            );
            attrs.insert(
                "routeMode".to_string(),
                Value::String(val_str_or_empty(p.get("routeMode"))),
            );
            attrs.insert(
                "routeDecision".to_string(),
                Value::String(val_str_or_empty(p.get("routeDecision"))),
            );
            attrs.insert(
                "failureStage".to_string(),
                Value::String(val_str_or_empty(p.get("failureStage"))),
            );
            attrs.insert(
                "durationMs".to_string(),
                Value::from(safe_nonnegative_int(p.get("durationMs"), 0)),
            );
        }
        close_span_value(&mut self.spans[req_idx], Some(ts), Some(request_status));

        let failure = matches!(request_status, "error" | "aborted");
        let is_provider_attempt =
            span_attr_str(&self.spans[req_idx], "requestLevel") == "provider_attempt";
        let err_kind = val_str_or_empty(p.get("errorKind"));
        if is_provider_attempt {
            if failure {
                if let Some(ref win) = self.ttft_open {
                    let belongs = win.request.as_ref().is_some_and(|r| {
                        self.attempts_by_request
                            .get(r)
                            .is_some_and(|list| list.contains(&req_idx))
                    });
                    if belongs {
                        self.fail_ttft(ts, request_status, p.get("statusCode"), "", &err_kind);
                    }
                }
            }
        } else {
            let matches_open = self.ttft_open.as_ref().is_some_and(|w| {
                w.request.is_none() || w.request.as_deref() == Some(request_id.as_str())
            });
            if matches_open {
                if failure {
                    self.fail_ttft(ts, request_status, p.get("statusCode"), "", &err_kind);
                } else {
                    self.close_ttft(ts, "unknown", true);
                }
            }
            if self.open_logical_request.as_deref() == Some(request_id.as_str()) {
                self.open_logical_request = None;
            }
        }

        if let Some(isolation) = p.get("observerIsolation").and_then(Value::as_object) {
            let mut iso_out = Map::new();
            for &key in &[
                "providerDispatches",
                "deferredEvents",
                "deferredCheckpoints",
                "droppedEvents",
                "deliveryFailures",
                "flushIncomplete",
                "diagnosticFailures",
            ] {
                if let Some(v) = isolation.get(key) {
                    if key == "flushIncomplete" {
                        iso_out.insert(key.to_string(), Value::Bool(is_truthy(Some(v))));
                    } else {
                        iso_out.insert(
                            key.to_string(),
                            Value::from(safe_nonnegative_int(Some(v), 0)),
                        );
                    }
                }
            }
            if let Some(attrs) = self.spans[req_idx]
                .get_mut("attrs")
                .and_then(Value::as_object_mut)
            {
                attrs.insert("observerIsolation".to_string(), Value::Object(iso_out));
            }
            let dispatches_is_one = isolation.get("providerDispatches") == Some(&Value::from(1));
            let has_loss = [
                "droppedEvents",
                "deliveryFailures",
                "flushIncomplete",
                "diagnosticFailures",
            ]
            .iter()
            .any(|k| is_truthy(isolation.get(*k)));
            if dispatches_is_one && !has_loss {
                self.single_dispatch_requests.insert(request_id);
            }
        }
    }

    fn on_phase(&mut self, p: &Value, ts: i64) {
        let ph = val_str_or_empty(p.get("phase"));
        let rule = self.phase_rules.get(&ph).cloned();
        if ph == PHASE_WAITING_MODEL || ph == PHASE_STREAM_STALLED {
            if let Some(idx) = self.open_phase_span {
                if span_kind_of(&self.spans[idx]) == "retry_wait" {
                    return;
                }
            }
            if ph == PHASE_WAITING_MODEL && self.ttft_open.is_some() {
                return;
            }
        }
        let coalesce = self.open_phase_span.is_some_and(|idx| {
            self.spans[idx].get("name").and_then(Value::as_str) == Some(ph.as_str())
                && matches!(rule.as_deref(), Some("retry_wait" | "compaction"))
        });
        if self.open_phase_span.is_some() && !coalesce {
            self.close_phase_span(ts, "done");
        }
        match rule.as_deref() {
            Some("ttft") => {
                if self.ttft_open.is_some() {
                    self.close_ttft(ts, "done", false);
                }
                let model = val_str_or_empty(p.get("model"));
                self.open_ttft(ts, &model, None);
            }
            Some("retry_wait" | "compaction") => {
                if coalesce {
                    if let Some(idx) = self.open_phase_span {
                        if let Some(attrs) = self.spans[idx]
                            .get_mut("attrs")
                            .and_then(Value::as_object_mut)
                        {
                            if let Some(att) = p.get("attempt") {
                                if !att.is_null() {
                                    attrs.insert("attempt".to_string(), att.clone());
                                }
                            }
                            if is_truthy(p.get("detail")) {
                                attrs.insert(
                                    "detail".to_string(),
                                    p.get("detail").cloned().unwrap_or(Value::Null),
                                );
                            }
                        }
                    }
                } else {
                    let is_retry = rule.as_deref() == Some("retry_wait");
                    let (kind, ckey, count) = if is_retry {
                        self.note_retry(p, ts);
                        self.wait_count += 1;
                        ("retry_wait", "wait", self.wait_count)
                    } else {
                        self.compact_count += 1;
                        ("compaction", "compact", self.compact_count)
                    };
                    let mut attrs = Map::new();
                    attrs.insert(
                        "detail".to_string(),
                        Value::String(val_str_or_empty(p.get("detail"))),
                    );
                    attrs.insert(
                        "detailKey".to_string(),
                        Value::String(val_str_or_empty(p.get("detailKey"))),
                    );
                    attrs.insert(
                        "attempt".to_string(),
                        p.get("attempt").cloned().unwrap_or(Value::Null),
                    );
                    attrs.insert(
                        "bucket".to_string(),
                        Value::String(val_str_or_empty(p.get("bucket"))),
                    );
                    attrs.insert(
                        "statusCode".to_string(),
                        p.get("statusCode").cloned().unwrap_or(Value::Null),
                    );
                    attrs.insert(
                        "model".to_string(),
                        Value::String(val_str_or_empty(p.get("model"))),
                    );
                    let idx = self.push_span(
                        &format!("{ckey}.{count}"),
                        Some("turn"),
                        1,
                        kind,
                        &ph,
                        Some(ts),
                        "running",
                        attrs,
                    );
                    self.open_phase_span = Some(idx);
                }
            }
            _ => {}
        }
    }

    fn on_delta(&mut self, ts: i64) {
        if let Some(ref open) = self.ttft_open {
            if let Some(t_start) = span_t_start(&self.spans[open.span_idx]) {
                if ts >= t_start {
                    self.close_ttft(ts, "done", false);
                }
            }
        }
        self.ttft_resume_round = None;
    }

    fn on_tool_start(&mut self, p: &Value, ts: i64) {
        if self.ttft_open.is_some() {
            self.close_ttft(ts, "done", false);
        }
        self.ttft_resume_round = None;

        let raw_call_id = p.get("toolCallId");
        let call_id_val = match raw_call_id {
            Some(v) if is_truthy(Some(v)) => v.clone(),
            _ => Value::String(String::new()),
        };
        let call_id_is_str = call_id_val.is_string();
        let call_id_str = val_str_or_empty(Some(&call_id_val));

        let t_start = if is_truthy(p.get("tStart")) {
            as_int_like(p.get("tStart")).unwrap_or(ts)
        } else {
            ts
        };
        let rk = self.tool_event_round_key(p);
        let owner_round = self
            .current_round_key
            .clone()
            .or_else(|| self.last_round_key.clone());
        let (parent, depth) = match &owner_round {
            Some(r) if self.rounds.contains_key(r) => {
                (span_id_of(&self.spans[self.rounds[r]]), 2i64)
            }
            _ => ("turn".to_string(), 1i64),
        };
        if parent == "turn" {
            self.flat_tool_count += 1;
        }
        if let Some(ref r) = owner_round {
            if let Some(&rnd_idx) = self.rounds.get(r) {
                if let Some(rnd_end) = span_t_end(&self.spans[rnd_idx]) {
                    if t_start > rnd_end {
                        if let Some(obj) = self.spans[rnd_idx].as_object_mut() {
                            obj.insert("tEnd".to_string(), Value::from(t_start));
                        }
                    }
                }
            }
        }
        let occ_token = if call_id_str.is_empty() {
            "__anonymous__".to_string()
        } else {
            call_id_str.clone()
        };
        let occ_key = (rk.clone(), occ_token);
        let occurrence = *self.tool_span_occurrences.get(&occ_key).unwrap_or(&0) + 1;
        self.tool_span_occurrences.insert(occ_key, occurrence);

        let tool_span_token = if !call_id_str.is_empty() {
            call_id_str.clone()
        } else {
            format!("anonymous-{occurrence}")
        };
        let occ_suffix = if occurrence == 1 {
            String::new()
        } else {
            format!(".occ{occurrence}")
        };
        let tool_name = val_str_or_empty(p.get("toolName"));
        let span_name = if tool_name.is_empty() {
            "tool".to_string()
        } else {
            tool_name.clone()
        };
        let query = truncate_chars(&val_str_or_empty(p.get("query")), 200);
        let mut attrs = Map::new();
        attrs.insert("toolName".to_string(), Value::String(tool_name.clone()));
        attrs.insert("query".to_string(), Value::String(query));
        attrs.insert("roundKey".to_string(), Value::String(rk.clone()));
        attrs.insert("toolCallId".to_string(), call_id_val);

        let sp_idx = self.push_span(
            &format!("{parent}.tool.{tool_span_token}{occ_suffix}"),
            Some(&parent),
            depth,
            "tool",
            &span_name,
            Some(t_start),
            "running",
            attrs,
        );
        let sp_sid = span_id_of(&self.spans[sp_idx]);
        self.tool_owner_round.insert(sp_idx, owner_round);
        self.open_tools.push((sp_sid.clone(), sp_idx));
        if call_id_is_str {
            self.tool_call_id_is_str.insert(sp_idx);
            self.open_tools_by_call
                .entry((rk.clone(), call_id_str.clone()))
                .or_default()
                .push((sp_sid.clone(), sp_idx));
        }

        if !call_id_str.is_empty() {
            let approval_key = (rk, call_id_str);
            let pending_ts = self.pending_approval.get_mut(&approval_key).and_then(|v| {
                if v.is_empty() {
                    None
                } else {
                    Some(v.remove(0))
                }
            });
            if self
                .pending_approval
                .get(&approval_key)
                .is_some_and(Vec::is_empty)
            {
                self.pending_approval.remove(&approval_key);
            }
            if let Some(ap_ts) = pending_ts {
                let mut ap_attrs = Map::new();
                ap_attrs.insert("toolName".to_string(), Value::String(tool_name));
                let ap_idx = self.push_span(
                    &format!("{sp_sid}.appr"),
                    Some(&sp_sid),
                    depth + 1,
                    "approval_wait",
                    "approval",
                    Some(ap_ts),
                    "running",
                    ap_attrs,
                );
                self.tool_approval.insert(sp_idx, ap_idx);
            }
        }
    }

    fn on_write_approval_request(&mut self, p: &Value, ts: i64) {
        let cid = val_str_or_empty(p.get("toolCallId"));
        if cid.is_empty() {
            return;
        }
        let rk = self.tool_event_round_key(p);
        if let Some(tgt_idx) = self.find_open_tool(&rk, &cid, true, false) {
            if !self.tool_approval.contains_key(&tgt_idx) {
                let tgt_sid = span_id_of(&self.spans[tgt_idx]);
                let tgt_depth = self.spans[tgt_idx]
                    .get("depth")
                    .and_then(Value::as_i64)
                    .unwrap_or(1);
                let tool_name = span_attr_str(&self.spans[tgt_idx], "toolName");
                let mut attrs = Map::new();
                attrs.insert("toolName".to_string(), Value::String(tool_name));
                let ap_idx = self.push_span(
                    &format!("{tgt_sid}.appr"),
                    Some(&tgt_sid),
                    tgt_depth + 1,
                    "approval_wait",
                    "approval",
                    Some(ts),
                    "running",
                    attrs,
                );
                self.tool_approval.insert(tgt_idx, ap_idx);
                return;
            }
        }
        self.pending_approval.entry((rk, cid)).or_default().push(ts);
    }

    fn on_tool_progress(&mut self, p: &Value, ts: i64) {
        let cid = val_str_or_empty(p.get("toolCallId"));
        let rk = self.tool_event_round_key(p);
        let exec_start_val = p.get("execStartTs");
        let mut tgt = if !cid.is_empty() {
            self.find_open_tool(&rk, &cid, false, true)
        } else {
            None
        };
        if tgt.is_none() && !cid.is_empty() {
            tgt = self.find_open_tool(&rk, &cid, false, false);
        }
        if let Some(tgt_idx) = tgt {
            if is_truthy(exec_start_val) {
                let exec_start = as_int_like(exec_start_val).unwrap_or(ts);
                if !self.tool_exec_marked.contains(&tgt_idx) {
                    self.tool_exec_marked.insert(tgt_idx);
                    if let Some(&ap_idx) = self.tool_approval.get(&tgt_idx) {
                        close_span_value(&mut self.spans[ap_idx], Some(exec_start), Some("done"));
                        self.apply_budget(ap_idx);
                    } else {
                        let tgt_start = span_t_start(&self.spans[tgt_idx]).unwrap_or(ts);
                        if exec_start - tgt_start > 500 {
                            let tgt_sid = span_id_of(&self.spans[tgt_idx]);
                            let tgt_depth = self.spans[tgt_idx]
                                .get("depth")
                                .and_then(Value::as_i64)
                                .unwrap_or(1);
                            let mut sw_attrs = Map::new();
                            for &k in &["toolName", "toolCallId", "roundKey", "query"] {
                                let v = self.spans[tgt_idx]
                                    .get("attrs")
                                    .and_then(|a| a.get(k))
                                    .cloned()
                                    .filter(|v| is_truthy(Some(v)))
                                    .unwrap_or_else(|| Value::String(String::new()));
                                sw_attrs.insert(k.to_string(), v);
                            }
                            let sw_idx = self.push_span(
                                &format!("{tgt_sid}.spawn"),
                                Some(&tgt_sid),
                                tgt_depth + 1,
                                "spawn_wait",
                                "dispatch",
                                Some(tgt_start),
                                "running",
                                sw_attrs,
                            );
                            close_span_value(
                                &mut self.spans[sw_idx],
                                Some(exec_start),
                                Some("done"),
                            );
                            self.apply_budget(sw_idx);
                        }
                    }
                }
            }
        }
    }

    fn on_workspace_admission_wait(&mut self, p: &Value, _ts: i64) {
        let (Some(mut t_start), Some(mut t_end)) = (
            as_strict_int(p.get("waitStartedAtMs")),
            as_strict_int(p.get("waitEndedAtMs")),
        ) else {
            return;
        };
        t_end = t_start.max(t_end);
        let cid = val_str_or_empty(p.get("toolCallId"));
        let rk = self.tool_event_round_key(p);
        let owner_idx = if !cid.is_empty() {
            self.latest_tool_span(&rk, &cid)
        } else {
            None
        };
        let (span_id, parent, depth) = if let Some(oidx) = owner_idx {
            if let Some(os) = span_t_start(&self.spans[oidx]) {
                t_start = t_start.max(os);
            }
            if let Some(oe) = span_t_end(&self.spans[oidx]) {
                t_end = t_end.min(oe);
            }
            t_end = t_start.max(t_end);
            let osid = span_id_of(&self.spans[oidx]);
            let odepth = self.spans[oidx]
                .get("depth")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            (format!("{osid}.admission"), osid, odepth + 1)
        } else {
            self.admission_count += 1;
            (
                format!("admission.{}", self.admission_count),
                "turn".to_string(),
                1i64,
            )
        };

        let waiter_tool = {
            let from_p = p.get("toolName").filter(|v| is_truthy(Some(v)));
            match from_p {
                Some(v) => bounded_trace_text(Some(v), 80),
                None => owner_idx
                    .map(|oidx| truncate_chars(&span_attr_str(&self.spans[oidx], "toolName"), 80))
                    .unwrap_or_default(),
            }
        };
        let lock_str = format!(
            "{}:{}",
            val_str_or_empty(p.get("lockDomain")),
            val_str_or_empty(p.get("lockRoot"))
        );
        let held_val = match as_strict_int(p.get("holderHeldMs")) {
            Some(h) => Value::from(h),
            None => Value::Null,
        };
        let mut attrs = Map::new();
        attrs.insert("waiterTool".to_string(), Value::String(waiter_tool));
        attrs.insert(
            "holderTool".to_string(),
            Value::String(bounded_trace_text(p.get("holderTool"), 80)),
        );
        attrs.insert(
            "holderConversation".to_string(),
            Value::String(bounded_trace_text(p.get("holderConversation"), 96)),
        );
        attrs.insert("heldMs".to_string(), held_val);
        attrs.insert(
            "mode".to_string(),
            Value::String(bounded_trace_text(p.get("mode"), 32)),
        );
        attrs.insert(
            "lock".to_string(),
            Value::String(truncate_chars(&lock_str, 128)),
        );
        for &(name, limit) in &[
            ("waiterClaims", 400usize),
            ("holderTask", 96usize),
            ("holderMode", 48usize),
            ("holderClaims", 400usize),
            ("holderCommand", 200usize),
        ] {
            if is_truthy(p.get(name)) {
                attrs.insert(
                    name.to_string(),
                    Value::String(bounded_trace_text(p.get(name), limit)),
                );
            }
        }
        // _admission_waiter_identity
        attrs.insert(
            "waiterCallId".to_string(),
            Value::String(bounded_trace_text(p.get("toolCallId"), 96)),
        );
        let waiter_rk = match p.get("roundNum") {
            Some(v) if !v.is_null() => value_to_py_str(v),
            _ => owner_idx
                .map(|oidx| span_attr_str(&self.spans[oidx], "roundKey"))
                .unwrap_or_default(),
        };
        attrs.insert("waiterRoundKey".to_string(), Value::String(waiter_rk));
        let waiter_q = owner_idx
            .map(|oidx| span_attr_str(&self.spans[oidx], "query"))
            .unwrap_or_default();
        attrs.insert("waiterQuery".to_string(), Value::String(waiter_q));

        let sp_idx = self.push_span(
            &span_id,
            Some(&parent),
            depth,
            "admission_wait",
            "workspace admission",
            Some(t_start),
            "running",
            attrs,
        );
        let outcome = p.get("outcome").and_then(Value::as_str).unwrap_or("");
        let st = match outcome {
            "admitted" => "done",
            "cancelled" => "aborted",
            _ => "error",
        };
        close_span_value(&mut self.spans[sp_idx], Some(t_end), Some(st));
        self.apply_budget(sp_idx);
    }

    fn on_tool_result(&mut self, p: &Value, ts: i64, event_type: &str) {
        let cid = val_str_or_empty(p.get("toolCallId"));
        let rk = self.tool_event_round_key(p);
        let mut tgt = if !cid.is_empty() {
            self.take_open_tool(&rk, &cid)
        } else {
            None
        };
        if tgt.is_none() && cid.is_empty() {
            tgt = self.take_open_tool(&rk, "");
        }
        if let Some(tgt_idx) = tgt {
            let mut verdict = val_str_or_empty(p.get("status"));
            if verdict.is_empty() && event_type == "tool_complete" && is_truthy(p.get("isError")) {
                verdict = "error".to_string();
            }
            let st = match verdict.as_str() {
                "" | "done" => "done".to_string(),
                "error" => "error".to_string(),
                other => other.to_string(),
            };
            let close_st = if matches!(st.as_str(), "done" | "error" | "aborted") {
                st.as_str()
            } else {
                "error"
            };
            let end_ts = if is_truthy(p.get("tEnd")) {
                as_int_like(p.get("tEnd")).unwrap_or(ts)
            } else {
                ts
            };
            self.close_tool(
                tgt_idx,
                end_ts,
                close_st,
                false,
                Some("unknown"),
                Some(true),
            );
            if st != "done" {
                if let Some(attrs) = self.spans[tgt_idx]
                    .get_mut("attrs")
                    .and_then(Value::as_object_mut)
                {
                    attrs.insert("verdict".to_string(), Value::String(st));
                }
            }
            self.apply_budget(tgt_idx);
            let tgt_end = span_t_end(&self.spans[tgt_idx]);
            if let Some(Some(owner_rk)) = self.tool_owner_round.get(&tgt_idx) {
                if let Some(&rnd_idx) = self.rounds.get(owner_rk) {
                    if let (Some(te), Some(re)) = (tgt_end, span_t_end(&self.spans[rnd_idx])) {
                        if te > re {
                            if let Some(obj) = self.spans[rnd_idx].as_object_mut() {
                                obj.insert("tEnd".to_string(), Value::from(te));
                            }
                        }
                    }
                }
            }
        }
    }

    fn on_compaction(&mut self, p: &Value, ts: i64) {
        let already = self.open_phase_span.is_some_and(|idx| {
            self.spans[idx].get("name").and_then(Value::as_str) == Some(PHASE_COMPACTING)
        });
        if !already {
            self.close_phase_span(ts, "done");
            self.compact_count += 1;
            let mut attrs = Map::new();
            attrs.insert(
                "detail".to_string(),
                Value::String(val_str_or_empty(p.get("detail"))),
            );
            let idx = self.push_span(
                &format!("compact.{}", self.compact_count),
                Some("turn"),
                1,
                "compaction",
                PHASE_COMPACTING,
                Some(ts),
                "running",
                attrs,
            );
            self.open_phase_span = Some(idx);
        }
    }

    fn on_compaction_done(&mut self, ts: i64) {
        if let Some(idx) = self.open_phase_span {
            if span_kind_of(&self.spans[idx]) == "compaction" {
                self.close_phase_span(ts, "done");
            }
        }
    }

    fn on_round_usage(&mut self, p: &Value, ts: i64) {
        let empty = Value::Object(Map::new());
        let u = p.get("usage").filter(|v| v.is_object()).unwrap_or(&empty);
        let net_route = u.get("_network_route").and_then(Value::as_object);
        let route_id = net_route
            .and_then(|m| m.get("routeId"))
            .filter(|v| is_truthy(Some(v)))
            .map(|v| val_str_or_empty(Some(v)))
            .unwrap_or_default();
        let route_mode = net_route
            .and_then(|m| m.get("routeMode"))
            .filter(|v| is_truthy(Some(v)))
            .map(|v| val_str_or_empty(Some(v)))
            .unwrap_or_default();
        let stream_state = val_str_or_empty(u.get("_stream_state"));
        let semantic_timeout = is_truthy(u.get("_semantic_progress_timeout"))
            || stream_state == "semantic_progress_timeout";
        let no_actionable = is_truthy(u.get("_no_actionable_timeout"));
        let stream_elapsed = as_int_like(u.get("stream_elapsed_ms")).unwrap_or(0);

        let mut rec = Map::new();
        rec.insert(
            "tag".to_string(),
            Value::String(val_str_or_empty(p.get("tag"))),
        );
        rec.insert(
            "model".to_string(),
            Value::String(val_str_or_empty(p.get("model"))),
        );
        rec.insert(
            "tokensIn".to_string(),
            Value::from(as_int_like(p.get("tokensIn")).unwrap_or(0)),
        );
        rec.insert(
            "tokensOut".to_string(),
            Value::from(as_int_like(p.get("tokensOut")).unwrap_or(0)),
        );
        rec.insert(
            "traceId".to_string(),
            Value::String(val_str_or_empty(u.get("trace_id"))),
        );
        rec.insert("streamElapsedMs".to_string(), Value::from(stream_elapsed));
        rec.insert("routeId".to_string(), Value::String(route_id));
        rec.insert("routeMode".to_string(), Value::String(route_mode));
        rec.insert(
            "failureStage".to_string(),
            Value::String(val_str_or_empty(u.get("_failure_stage"))),
        );
        rec.insert("streamState".to_string(), Value::String(stream_state));
        rec.insert(
            "semanticProgressTimeout".to_string(),
            Value::Bool(semantic_timeout),
        );
        rec.insert(
            "noActionableTimeout".to_string(),
            Value::Bool(no_actionable),
        );

        if semantic_timeout || no_actionable {
            let stall_win = if u
                .get("_semantic_idle_timeout_ms")
                .is_none_or(Value::is_null)
            {
                safe_seconds_to_ms(u.get("_no_actionable_timeout_s"), 0.0)
            } else {
                safe_nonnegative_int(u.get("_semantic_idle_timeout_ms"), 0)
            };
            let idle_age = if u
                .get("_semantic_progress_idle_ms")
                .is_none_or(Value::is_null)
            {
                safe_seconds_to_ms(u.get("_no_actionable_stall_elapsed_s"), 0.0)
            } else {
                safe_nonnegative_int(u.get("_semantic_progress_idle_ms"), 0)
            };
            let req_elapsed = safe_seconds_to_ms(
                u.get("_no_actionable_request_elapsed_s"),
                (stream_elapsed as f64) / 1000.0,
            );
            rec.insert("semanticStallWindowMs".to_string(), Value::from(stall_win));
            rec.insert(
                "lastSemanticProgressAgeMs".to_string(),
                Value::from(idle_age),
            );
            rec.insert("requestElapsedMs".to_string(), Value::from(req_elapsed));
            rec.insert(
                "reasoningChars".to_string(),
                Value::from(safe_nonnegative_int(
                    u.get("_no_actionable_reasoning_chars"),
                    0,
                )),
            );
            rec.insert(
                "reasoningChunks".to_string(),
                Value::from(safe_nonnegative_int(
                    u.get("_no_actionable_reasoning_chunks"),
                    0,
                )),
            );
            rec.insert(
                "sseChunks".to_string(),
                Value::from(safe_nonnegative_int(u.get("_chunks_received"), 0)),
            );
        }
        if let Some(u_map) = u.as_object() {
            if u_map.contains_key("_response_headers_ms") {
                rec.insert(
                    "responseHeadersMs".to_string(),
                    Value::from(safe_nonnegative_int(u_map.get("_response_headers_ms"), 0)),
                );
            }
        }
        self.apply_dispatch_first_token(u);
        let key = match &self.current_round_key {
            Some(rk) => rk.clone(),
            None => value_to_py_str(p.get("roundNum").unwrap_or(&Value::Null)),
        };
        if self.rounds.contains_key(&key) {
            self.usage_by_round
                .entry(key.clone())
                .or_default()
                .push(Value::Object(rec));
            if self.current_round_key.as_deref() == Some(key.as_str()) {
                self.response_rounds.insert(key, Some((ts, stream_elapsed)));
            }
        } else {
            self.usage_orphans.push((key, Value::Object(rec)));
        }
    }

    fn on_step_start(&mut self, p: &Value, ts: i64) {
        self.flow_seen = true;
        self.saw_step_markers = true;
        self.settle_from = None;
        let node_id = truncate_chars(&val_str_or_empty(p.get("node_id")), 120);
        let open_list: Vec<(String, usize)> = std::mem::take(&mut self.open_steps);
        for (_, idx) in open_list {
            close_span_value(&mut self.spans[idx], Some(ts), Some("unknown"));
            if let Some(obj) = self.spans[idx].as_object_mut() {
                obj.insert("truncated".to_string(), Value::Bool(true));
            }
            self.apply_budget(idx);
        }
        self.step_count += 1;
        let raw_name = {
            let n = val_str_or_empty(p.get("name"));
            if !n.is_empty() {
                n
            } else {
                let r = val_str_or_empty(p.get("role"));
                if !r.is_empty() {
                    r
                } else {
                    "flow step".to_string()
                }
            }
        };
        let mut attrs = Map::new();
        attrs.insert("nodeId".to_string(), Value::String(node_id.clone()));
        attrs.insert(
            "role".to_string(),
            Value::String(truncate_chars(&val_str_or_empty(p.get("role")), 80)),
        );
        let idx = self.push_span(
            &format!("flowstep.{}", self.step_count),
            Some("turn"),
            1,
            "flow_step",
            &truncate_chars(&raw_name, 160),
            Some(ts),
            "running",
            attrs,
        );
        if !node_id.is_empty() {
            self.open_steps.push((node_id, idx));
        }
    }

    fn on_step_complete(&mut self, p: &Value, ts: i64) {
        self.flow_seen = true;
        self.saw_step_markers = true;
        let node_id = truncate_chars(&val_str_or_empty(p.get("node_id")), 120);
        if let Some(pos) = self.open_steps.iter().position(|(id, _)| id == &node_id) {
            let (_, idx) = self.open_steps.remove(pos);
            let raw = val_str_or_empty(p.get("status"));
            let st = match raw.as_str() {
                "completed" | "done" | "ok" | "success" => "done",
                "failed" | "error" => "error",
                "aborted" => "aborted",
                _ => "unknown",
            };
            close_span_value(&mut self.spans[idx], Some(ts), Some(st));
            self.apply_budget(idx);
        }
        self.settle_from = Some(ts);
    }

    fn finish_startup_and_settlement(&mut self, settle_ts: i64) {
        if !self.startup_done && self.startup_span.is_some() {
            let st = if self.running { "running" } else { "unknown" };
            self.close_startup(settle_ts, st);
        }
        if !self.running {
            if let (Some(end_ms), Some(settle_from)) = (self.end_ms, self.settle_from) {
                if end_ms > settle_from {
                    let st = self.status.clone();
                    let idx = self.push_span(
                        "finalize",
                        Some("turn"),
                        1,
                        "finalize",
                        "finalize",
                        Some(settle_from),
                        "running",
                        Map::new(),
                    );
                    close_span_value(&mut self.spans[idx], Some(end_ms), Some(&st));
                }
            }
        }
    }

    fn shrink_lost_request_round(
        &mut self,
        rnd_idx: usize,
        llm_idx: usize,
        usage: Option<(i64, i64)>,
    ) {
        self.lost_request_rounds += 1;
        if let Some(attrs) = self.spans[rnd_idx]
            .get_mut("attrs")
            .and_then(Value::as_object_mut)
        {
            attrs.insert(
                "requestEvidence".to_string(),
                Value::String("lost".to_string()),
            );
        }
        let llm_start = span_t_start(&self.spans[llm_idx]).unwrap_or(0);
        let llm_end = span_t_end(&self.spans[llm_idx]).unwrap_or(llm_start);
        let mut start = llm_start;
        let mut end = llm_start;
        if let Some((usage_end, elapsed)) = usage {
            if elapsed > 0 {
                start = llm_start.max(llm_end.min(usage_end - elapsed));
                end = start.max(llm_end.min(usage_end));
            }
        }
        if let Some(obj) = self.spans[llm_idx].as_object_mut() {
            obj.insert("tStart".to_string(), Value::from(start));
            obj.insert("tEnd".to_string(), Value::from(end));
            obj.insert("truncated".to_string(), Value::Bool(true));
        }
    }

    fn derive_round_windows(&mut self) {
        let uses_requests = self.round_requests.values().any(|v| !v.is_empty());
        let len = self.round_order.len();
        if len == 0 {
            return;
        }
        let last = len - 1;
        let round_order = self.round_order.clone();
        for (index, key) in round_order.iter().enumerate() {
            let rnd_idx = self.rounds[key];
            let Some(&llm_idx) = self.round_llm.get(key) else {
                continue;
            };
            let (Some(llm_start), Some(llm_end)) = (
                span_t_start(&self.spans[llm_idx]),
                span_t_end(&self.spans[llm_idx]),
            ) else {
                continue;
            };
            let status = if self.running && index == last {
                "running"
            } else {
                "done"
            };
            let req_spans: Vec<(i64, i64)> = self
                .round_requests
                .get(key)
                .map(|v| {
                    v.iter()
                        .filter_map(|&idx| {
                            Some((
                                span_t_start(&self.spans[idx])?,
                                span_t_end(&self.spans[idx])?,
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut prep_to: Option<i64> = None;
            let mut settle_from = llm_end;
            if !req_spans.is_empty() {
                prep_to = req_spans.iter().map(|(s, _)| *s).min();
                settle_from = req_spans.iter().map(|(_, e)| *e).max().unwrap_or(llm_end);
            } else if uses_requests && self.response_rounds.contains_key(key) {
                let usage = self.response_rounds.get(key).copied().flatten();
                self.shrink_lost_request_round(rnd_idx, llm_idx, usage);
                continue;
            } else if uses_requests {
                prep_to = Some(llm_end);
            }
            let settle_to = if index < last {
                span_t_start(&self.spans[self.rounds[&round_order[index + 1]]])
            } else {
                Some(llm_end)
            };
            let rnd_sid = span_id_of(&self.spans[rnd_idx]);
            for (kind, name, ts, te) in [
                ("round_prep", "prep", Some(llm_start), prep_to),
                ("round_settle", "settle", Some(settle_from), settle_to),
            ] {
                if let (Some(a), Some(b)) = (ts, te) {
                    if b <= a {
                        continue;
                    }
                    let idx = self.push_span(
                        &format!("{rnd_sid}.{name}"),
                        Some(&rnd_sid),
                        2,
                        kind,
                        name,
                        Some(a),
                        "running",
                        Map::new(),
                    );
                    close_span_value(&mut self.spans[idx], Some(b), Some(status));
                }
            }
        }
    }

    pub fn finish(&mut self, boundary_ms: i64) {
        let settle_ts = boundary_ms;
        self.finish_startup_and_settlement(settle_ts);
        if self.running {
            self.close_ttft(settle_ts, "running", false);
        } else {
            self.close_ttft(settle_ts, "unknown", true);
        }
        if self.open_phase_span.is_some() {
            let st = if self.running { "running" } else { "unknown" };
            self.close_phase_span(settle_ts, st);
        }
        let open_tools: Vec<usize> = self.open_tools.iter().map(|(_, idx)| *idx).collect();
        let running = self.running;
        let st = if running { "running" } else { "unknown" };
        for tidx in open_tools {
            self.close_tool(tidx, settle_ts, st, !running, None, None);
        }
        self.open_tools.clear();
        self.open_tools_by_call.clear();

        let open_reqs: Vec<usize> = self
            .open_model_requests
            .drain()
            .map(|(_, idx)| idx)
            .collect();
        for ridx in open_reqs {
            close_span_value(&mut self.spans[ridx], Some(settle_ts), Some(st));
            if !running {
                if let Some(obj) = self.spans[ridx].as_object_mut() {
                    obj.insert("truncated".to_string(), Value::Bool(true));
                }
            }
        }

        let round_order = self.round_order.clone();
        for rk in &round_order {
            let rnd_idx = self.rounds[rk];
            if let Some(&llm_idx) = self.round_llm.get(rk) {
                if self.spans[llm_idx].get("tEnd").is_none_or(Value::is_null) {
                    let close_at = span_t_end(&self.spans[rnd_idx])
                        .filter(|&v| v != 0)
                        .unwrap_or(settle_ts);
                    close_span_value(&mut self.spans[llm_idx], Some(close_at), Some(st));
                }
                self.apply_budget(llm_idx);
            }
            if self.spans[rnd_idx].get("tEnd").is_none_or(Value::is_null) {
                close_span_value(&mut self.spans[rnd_idx], Some(settle_ts), Some(st));
                if !running {
                    if let Some(obj) = self.spans[rnd_idx].as_object_mut() {
                        obj.insert("truncated".to_string(), Value::Bool(true));
                    }
                }
            }
        }

        let open_steps = std::mem::take(&mut self.open_steps);
        for (_, idx) in open_steps {
            close_span_value(&mut self.spans[idx], Some(settle_ts), Some(st));
            if !running {
                if let Some(obj) = self.spans[idx].as_object_mut() {
                    obj.insert("truncated".to_string(), Value::Bool(true));
                }
            }
            self.apply_budget(idx);
        }

        let orphans = std::mem::take(&mut self.usage_orphans);
        for (key, rec) in orphans {
            self.usage_by_round.entry(key).or_default().push(rec);
        }
        let usage_map = std::mem::take(&mut self.usage_by_round);
        for (key, attempts) in usage_map {
            if let Some(&llm_idx) = self.round_llm.get(&key) {
                let first_model = attempts
                    .first()
                    .and_then(|a| a.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                if let Some(attrs) = self.spans[llm_idx]
                    .get_mut("attrs")
                    .and_then(Value::as_object_mut)
                {
                    attrs.insert("attempts".to_string(), Value::Array(attempts));
                    if let Some(m) = first_model {
                        attrs.insert("model".to_string(), Value::String(m));
                    }
                }
            }
        }

        self.derive_round_windows();

        for sp in &mut self.spans {
            if let Some(attrs) = sp.get_mut("attrs").and_then(Value::as_object_mut) {
                attrs.remove("_llm");
                attrs.remove("_llm_closed");
                attrs.remove("_approval");
                attrs.remove("_execMarked");
                attrs.remove("_ownerRound");
            }
        }
    }
}

fn parse_budget_table(
    val: Option<&Value>,
    default: HashMap<String, Option<i64>>,
) -> HashMap<String, Option<i64>> {
    let Some(map) = val.and_then(Value::as_object) else {
        return default;
    };
    let mut out = HashMap::with_capacity(map.len());
    for (k, v) in map {
        let entry = if v.is_null() {
            None
        } else {
            as_int_like(Some(v))
        };
        out.insert(k.clone(), entry);
    }
    out
}

fn parse_string_map(
    val: Option<&Value>,
    default: HashMap<String, String>,
) -> HashMap<String, String> {
    let Some(map) = val.and_then(Value::as_object) else {
        return default;
    };
    map.iter()
        .map(|(k, v)| (k.clone(), val_str_or_empty(Some(v))))
        .collect()
}

fn parse_string_set(val: Option<&Value>, default: HashSet<String>) -> HashSet<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return default;
    };
    arr.iter().map(|v| val_str_or_empty(Some(v))).collect()
}

pub fn event_read_failed_trace(
    task_id: &str,
    pending_event: Option<&Value>,
    now_ms: i64,
    status_history: &[Value],
    status_dropped_count: i64,
) -> Value {
    let empty = Value::Object(Map::new());
    let event = pending_event.filter(|v| v.is_object()).unwrap_or(&empty);
    let t_end = match as_strict_int(event.get("executionAtMs")) {
        Some(v) if v > 0 => v,
        _ => now_ms,
    };
    let (history, dropped) =
        settled_status_history(status_history, status_dropped_count, t_end, false);
    let ev_type = val_str_or_empty(event.get("type"));
    let mut doc = Map::new();
    doc.insert("version".to_string(), Value::from(TRACE_CONTRACT_VERSION));
    doc.insert("taskId".to_string(), Value::String(task_id.to_string()));
    doc.insert("eventsAvailable".to_string(), Value::Bool(true));
    doc.insert("eventLogAvailable".to_string(), Value::Bool(false));
    doc.insert(
        "source".to_string(),
        Value::String("turn-snapshot".to_string()),
    );
    doc.insert(
        "status".to_string(),
        Value::String(terminal_trace_status(&ev_type, event).to_string()),
    );
    doc.insert("running".to_string(), Value::Bool(false));
    doc.insert("coverage".to_string(), Value::String("partial".to_string()));
    doc.insert(
        "coverageReason".to_string(),
        Value::String(TRACE_COVERAGE_EVENT_READ_FAILED.to_string()),
    );
    doc.insert(
        "clockSource".to_string(),
        Value::String("legacy-wall".to_string()),
    );
    doc.insert("tEnd".to_string(), Value::from(t_end));
    doc.insert("statusHistory".to_string(), Value::Array(history));
    let clock_id = event.get("executionClockId").and_then(Value::as_str);
    let origin = as_strict_int(event.get("executionOriginAtMs"));
    if let (Some(cid), Some(orig)) = (clock_id, origin) {
        if !cid.is_empty() && orig > 0 && orig <= t_end {
            doc.insert(
                "clockSource".to_string(),
                Value::String("server-monotonic".to_string()),
            );
            doc.insert("tStart".to_string(), Value::from(orig));
            doc.insert("totalMs".to_string(), Value::from(t_end - orig));
        }
    }
    if dropped > 0 {
        doc.insert("statusDroppedCount".to_string(), Value::from(dropped));
    }
    Value::Object(doc)
}

#[allow(clippy::too_many_arguments)]
pub fn fold_rows(
    task_id: &str,
    mut rows: Vec<Value>,
    mut now_ms: i64,
    pending_event: Option<&Value>,
    pending_sequence: Option<i64>,
    implicit_now: bool,
    mut missing_live_clock: bool,
    live_clock_id: Option<&str>,
    live_clock_origin: Option<i64>,
    event_limit: bool,
    status_history: Option<&[Value]>,
    status_dropped_count: i64,
    want_ledger: bool,
    phase_rules: HashMap<String, String>,
    phase_close_types: HashSet<String>,
    startup_stages: HashMap<String, String>,
    tool_budgets: HashMap<String, Option<i64>>,
    kind_budgets: HashMap<String, Option<i64>>,
) -> Value {
    let has_pending = pending_event.is_some_and(Value::is_object);
    if let Some(pe) = pending_event.filter(|v| v.is_object()) {
        let ev_type = val_str_or_empty(pe.get("type"));
        let max_eid = rows
            .iter()
            .map(|r| as_int_like(r.get("event_id")).unwrap_or(0))
            .max()
            .unwrap_or(-1);
        let seq = pending_sequence.unwrap_or(max_eid + 1);
        let exists = rows
            .iter()
            .any(|r| as_int_like(r.get("event_id")).unwrap_or(-1) == seq);
        if !exists {
            let ts = as_int_like(pe.get("executionAtMs")).unwrap_or(now_ms);
            rows.push(json!({
                "event_id": seq,
                "type": ev_type,
                "payload": pe.clone(),
                "ts_ms": ts,
            }));
            rows.sort_by_key(|r| as_int_like(r.get("event_id")).unwrap_or(0));
        }
    }

    let mut base = Map::new();
    base.insert("version".to_string(), Value::from(TRACE_CONTRACT_VERSION));
    base.insert("taskId".to_string(), Value::String(task_id.to_string()));
    base.insert("eventsAvailable".to_string(), Value::Bool(!rows.is_empty()));
    base.insert(
        "eventLogAvailable".to_string(),
        Value::Bool(!rows.is_empty() && !has_pending),
    );
    base.insert("source".to_string(), Value::String("event-log".to_string()));

    if rows.is_empty() {
        return json!({
            "document": Value::Object(base),
            "ledger": Value::Null,
        });
    }

    let mut clocks: HashSet<(String, i64)> = HashSet::new();
    let mut legacy_evidence = false;
    for row in &rows {
        if let Some(p) = row.get("payload").filter(|v| is_truthy(Some(v))) {
            let cid = p.get("executionClockId").and_then(Value::as_str);
            let orig = as_strict_int(p.get("executionOriginAtMs"));
            if let (Some(c), Some(o)) = (cid, orig) {
                if !c.is_empty() {
                    clocks.insert((c.to_string(), o));
                }
            }
            if !is_truthy(p.get("executionClockId")) {
                legacy_evidence = true;
            }
        }
    }
    let clock_mixed = !clocks.is_empty() && (clocks.len() != 1 || legacy_evidence);
    let clock_source = if clock_mixed {
        "mixed"
    } else if !clocks.is_empty() {
        "server-monotonic"
    } else {
        "legacy-wall"
    };
    if implicit_now && clock_source == "server-monotonic" && live_clock_id.is_some() {
        let live_pair = live_clock_id
            .zip(live_clock_origin)
            .map(|(id, o)| (id.to_string(), o));
        missing_live_clock = live_pair.is_none_or(|pair| !clocks.contains(&pair));
    }

    let mut clock_regressed = false;
    let mut watermark = as_int_like(rows[0].get("ts_ms")).unwrap_or(0);
    for row in &mut rows {
        let ts = as_int_like(row.get("ts_ms")).unwrap_or(0);
        if ts < watermark {
            clock_regressed = true;
        }
        watermark = watermark.max(ts);
        if let Some(obj) = row.as_object_mut() {
            obj.insert("ts_ms".to_string(), Value::from(watermark));
        }
    }
    let has_terminal = rows
        .iter()
        .any(|r| is_terminal_type(&val_str_or_empty(r.get("type"))));
    if now_ms < watermark && !has_terminal {
        clock_regressed = true;
        now_ms = watermark;
    }

    let mut t0 = as_int_like(rows[0].get("ts_ms")).unwrap_or(0);
    if clock_source == "server-monotonic" {
        if let Some((_, origin)) = clocks.iter().next() {
            if *origin > 0 && *origin <= t0 {
                t0 = *origin;
            }
        }
    }

    let mut terminal_idx: Option<usize> = None;
    let mut flow_seen = false;
    let mut observer_gap = false;
    for (idx, r) in rows.iter().enumerate() {
        let et = val_str_or_empty(r.get("type"));
        if is_terminal_type(&et) {
            terminal_idx = Some(idx);
        } else if is_flow_event_type(&et) {
            flow_seen = true;
        }
        if et == "model_request_complete" {
            if let Some(iso) = r
                .get("payload")
                .and_then(|p| p.get("observerIsolation"))
                .and_then(Value::as_object)
            {
                if [
                    "droppedEvents",
                    "deliveryFailures",
                    "flushIncomplete",
                    "diagnosticFailures",
                ]
                .iter()
                .any(|k| is_truthy(iso.get(*k)))
                {
                    observer_gap = true;
                }
            }
        }
    }
    let running = terminal_idx.is_none();
    if running && clock_source == "server-monotonic" && missing_live_clock {
        now_ms = watermark;
    }
    let t_end_turn = terminal_idx.map(|i| as_int_like(rows[i].get("ts_ms")).unwrap_or(0));
    let mut eff_end = t_end_turn.unwrap_or(now_ms);
    if eff_end < t0 {
        eff_end = t0;
    }
    let status = match terminal_idx {
        None => "running".to_string(),
        Some(i) => {
            let et = val_str_or_empty(rows[i].get("type"));
            let empty = Value::Object(Map::new());
            let payload = rows[i].get("payload").unwrap_or(&empty);
            terminal_trace_status(&et, payload).to_string()
        }
    };

    let mut span_fold = TraceSpanFold::new(
        t0,
        running,
        status.clone(),
        t_end_turn,
        flow_seen,
        phase_rules,
        phase_close_types,
        startup_stages,
        tool_budgets,
        kind_budgets,
    );
    for row in &rows {
        span_fold.consume(row);
    }
    span_fold.finish(eff_end);

    let mut spans = span_fold.spans;
    let round_count = span_fold.round_order.len() as i64;
    let saw_round_markers = span_fold.saw_round_markers;
    let saw_step_markers = span_fold.saw_step_markers;
    let flow_seen = span_fold.flow_seen;
    let lost_request_rounds = span_fold.lost_request_rounds;

    for sp in &mut spans {
        if let (Some(a), Some(b)) = (span_t_start(sp), span_t_end(sp)) {
            if b < a {
                clock_regressed = true;
                if let Some(obj) = sp.as_object_mut() {
                    obj.insert("tEnd".to_string(), Value::from(a));
                }
            }
        }
    }

    let gaps = trace_gaps(&spans, t0, eff_end);
    let attribution = disjoint_attribution(&spans, t0, eff_end);
    let mut summary = disjoint_summary_from_attribution(&spans, t0, eff_end, Some(&attribution));
    summary.insert("totalMs".to_string(), Value::from(eff_end - t0));

    let ledger = if want_ledger {
        json!({
            "kindMs": Value::Object(attribution),
            "rounds": round_count,
            "roundAggregates": round_aggregates(&spans, t0, eff_end),
        })
    } else {
        Value::Null
    };

    let (ttft_ms, failed_attempt_ms) = first_token_summary(&spans);
    summary.insert("ttftMs".to_string(), Value::from(ttft_ms));
    summary.insert(
        "failedAttemptMs".to_string(),
        Value::from(failed_attempt_ms),
    );

    let mut over: Vec<Value> = Vec::new();
    for s in &spans {
        if is_truthy(s.get("overBudget")) {
            over.push(json!({
                "spanId": span_id_of(s),
                "kind": span_kind_of(s),
                "name": s.get("name").cloned().unwrap_or(Value::String(String::new())),
                "elapsedMs": span_elapsed(s),
                "budgetMs": s.get("budgetMs").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    summary.insert("overBudget".to_string(), Value::Array(over));

    let mut coverage = "full";
    let mut coverage_reason = "";
    if flow_seen && !saw_step_markers {
        coverage = "partial";
        coverage_reason = "flow";
    } else if !saw_round_markers && !saw_step_markers {
        coverage = "partial";
        coverage_reason = "no-round-markers";
    }
    if observer_gap || lost_request_rounds > 0 {
        coverage = "partial";
        coverage_reason = if observer_gap {
            "observer-gap"
        } else {
            "request-evidence-lost"
        };
    }
    if event_limit {
        coverage = "partial";
        coverage_reason = "event-limit";
    }
    if clock_regressed {
        coverage = "partial";
        coverage_reason = "clock-regression";
    }
    if clock_mixed {
        coverage = "partial";
        coverage_reason = "clock-domain-change";
    }
    if running && clock_source == "server-monotonic" && missing_live_clock {
        coverage = "partial";
        coverage_reason = "clock-unavailable";
    }

    let (folded_status_history, folded_status_dropped) = match status_history {
        None => fold_status_history(&rows, eff_end, running),
        Some(hist) => settled_status_history(hist, status_dropped_count, eff_end, running),
    };

    let mut indexed: Vec<(usize, Value)> = spans.into_iter().enumerate().collect();
    indexed.sort_by_key(|(orig_idx, s)| {
        let depth = s.get("depth").and_then(Value::as_i64).unwrap_or(0);
        let t_start = span_t_start(s).unwrap_or(0);
        (depth, t_start, *orig_idx)
    });
    let sorted_spans: Vec<Value> = indexed.into_iter().map(|(_, s)| s).collect();

    let mut doc = base;
    doc.insert("status".to_string(), Value::String(status));
    doc.insert("running".to_string(), Value::Bool(running));
    doc.insert("coverage".to_string(), Value::String(coverage.to_string()));
    doc.insert(
        "clockSource".to_string(),
        Value::String(clock_source.to_string()),
    );
    if !coverage_reason.is_empty() {
        doc.insert(
            "coverageReason".to_string(),
            Value::String(coverage_reason.to_string()),
        );
    }
    doc.insert("tStart".to_string(), Value::from(t0));
    doc.insert(
        "tEnd".to_string(),
        match t_end_turn {
            Some(t) => Value::from(t),
            None => Value::Null,
        },
    );
    doc.insert("totalMs".to_string(), Value::from(eff_end - t0));
    doc.insert("summary".to_string(), Value::Object(summary));
    doc.insert("spans".to_string(), Value::Array(sorted_spans));
    doc.insert("gaps".to_string(), Value::Array(gaps));
    doc.insert(
        "statusHistory".to_string(),
        Value::Array(folded_status_history),
    );
    if folded_status_dropped > 0 {
        doc.insert(
            "statusDroppedCount".to_string(),
            Value::from(folded_status_dropped),
        );
    }

    json!({
        "document": Value::Object(doc),
        "ledger": ledger,
    })
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "turn_trace.constants" => {
            let phase_rules: Map<String, Value> = default_phase_trace_rule()
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            let kind_budgets: Map<String, Value> = default_kind_budgets_ms()
                .into_iter()
                .map(|(k, v)| (k, v.map(Value::from).unwrap_or(Value::Null)))
                .collect();
            let startup_stages: Map<String, Value> = default_startup_stages()
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            let bucket_priority: Vec<Value> =
                BUCKET_PRIORITY.iter().map(|(k, b)| json!([k, b])).collect();
            let wait_splits: Vec<Value> = WAIT_SPLIT_FIELDS
                .iter()
                .map(|(k, f)| json!([k, f]))
                .collect();
            let orch_splits: Vec<Value> = ORCHESTRATION_SPLIT_FIELDS
                .iter()
                .map(|(k, f)| json!([k, f]))
                .collect();
            Ok(json!({
                "phase_trace_rule": Value::Object(phase_rules),
                "kind_budgets_ms": Value::Object(kind_budgets),
                "startup_stage_by_detail_key": Value::Object(startup_stages),
                "bucket_priority": bucket_priority,
                "wait_split_fields": wait_splits,
                "orchestration_split_fields": orch_splits,
                "round_aggregate_columns": ROUND_AGGREGATE_COLUMNS,
            }))
        }
        "turn_trace.disjoint_summary" => {
            let spans = payload
                .get("spans")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let t0 = as_int_like(payload.get("t0")).unwrap_or(0);
            let t1 = as_int_like(payload.get("t1")).unwrap_or(0);
            let custom_priorities: Vec<(String, String)> = payload
                .get("priorities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            Some((
                                pair.first()?.as_str()?.to_string(),
                                pair.get(1)?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if custom_priorities.is_empty() {
                let attr = payload.get("attribution").and_then(Value::as_object);
                Ok(Value::Object(disjoint_summary_from_attribution(
                    spans, t0, t1, attr,
                )))
            } else {
                let refs: Vec<(&str, &str)> = custom_priorities
                    .iter()
                    .map(|(a, b)| (a.as_str(), b.as_str()))
                    .collect();
                Ok(Value::Object(disjoint_summary(spans, t0, t1, &refs)))
            }
        }
        "turn_trace.disjoint_attribution" => {
            let spans = payload
                .get("spans")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let t0 = as_int_like(payload.get("t0")).unwrap_or(0);
            let t1 = as_int_like(payload.get("t1")).unwrap_or(0);
            Ok(Value::Object(disjoint_attribution(spans, t0, t1)))
        }
        "turn_trace.union_length" => {
            let intervals: Vec<(Option<i64>, Option<i64>)> = payload
                .get("intervals")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            Some((as_int_like(pair.first()), as_int_like(pair.get(1))))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::from(union_length(&intervals)))
        }
        "turn_trace.trace_gaps" => {
            let spans = payload
                .get("spans")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let t0 = as_int_like(payload.get("t0")).unwrap_or(0);
            let t1 = as_int_like(payload.get("t1")).unwrap_or(0);
            Ok(Value::Array(trace_gaps(spans, t0, t1)))
        }
        "turn_trace.round_aggregates" => {
            let spans = payload
                .get("spans")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let t0 = as_int_like(payload.get("t0")).unwrap_or(0);
            let t_end = as_int_like(payload.get("t_end")).unwrap_or(0);
            Ok(round_aggregates(spans, t0, t_end))
        }
        "turn_trace.first_token_summary" => {
            let spans = payload
                .get("spans")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (ttft, failed) = first_token_summary(spans);
            Ok(json!([ttft, failed]))
        }
        "turn_trace.apply_budget" => {
            let mut span = payload
                .get("span")
                .cloned()
                .unwrap_or(Value::Object(Map::new()));
            let tool_budgets =
                parse_budget_table(payload.get("tool_budgets"), default_tool_budgets_ms());
            let kind_budgets =
                parse_budget_table(payload.get("kind_budgets"), default_kind_budgets_ms());
            apply_budget_with_tables(&mut span, &tool_budgets, &kind_budgets);
            Ok(span)
        }
        "turn_trace.observe_event" => {
            let mut history = payload
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut sequence = as_int_like(payload.get("sequence")).unwrap_or(0);
            let mut dropped = as_int_like(payload.get("dropped")).unwrap_or(0);
            let event = payload.get("event").unwrap_or(&Value::Null);
            let now = as_int_like(payload.get("observed_at_ms")).unwrap_or(0);
            let prev_len = history.len();
            observe_status_event(&mut history, &mut sequence, &mut dropped, event, now);
            Ok(json!({
                "history": history,
                "sequence": sequence,
                "dropped": dropped,
                "closed_last": prev_len > 0 && history.last().is_some_and(|e| !e.get("tEnd").is_none_or(Value::is_null)),
            }))
        }
        "turn_trace.event_read_failed_trace" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let pending_event = payload.get("pending_event");
            let now_ms = as_int_like(payload.get("now_ms")).unwrap_or(0);
            let history = payload
                .get("status_history")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let dropped = as_int_like(payload.get("status_dropped_count")).unwrap_or(0);
            Ok(event_read_failed_trace(
                task_id,
                pending_event,
                now_ms,
                history,
                dropped,
            ))
        }
        "turn_trace.fold_spans" => {
            let t0 = as_int_like(payload.get("t0")).unwrap_or(0);
            let running = payload
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = payload
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("done")
                .to_string();
            let t_end_turn = as_int_like(payload.get("t_end_turn"));
            let flow_seen = payload
                .get("flow_seen")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let boundary_ms = as_int_like(payload.get("boundary_ms")).unwrap_or(t0);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let phase_rules =
                parse_string_map(payload.get("phase_rules"), default_phase_trace_rule());
            let phase_close_types = parse_string_set(
                payload.get("phase_close_types"),
                default_span_overlap_close_types(),
            );
            let startup_stages =
                parse_string_map(payload.get("startup_stages"), default_startup_stages());
            let tool_budgets =
                parse_budget_table(payload.get("tool_budgets"), default_tool_budgets_ms());
            let kind_budgets =
                parse_budget_table(payload.get("kind_budgets"), default_kind_budgets_ms());
            let mut fold = TraceSpanFold::new(
                t0,
                running,
                status,
                t_end_turn,
                flow_seen,
                phase_rules,
                phase_close_types,
                startup_stages,
                tool_budgets,
                kind_budgets,
            );
            for row in rows {
                fold.consume(row);
            }
            fold.finish(boundary_ms);
            Ok(json!({
                "spans": fold.spans,
                "round_order": fold.round_order,
                "saw_round_markers": fold.saw_round_markers,
                "saw_step_markers": fold.saw_step_markers,
                "flow_seen": fold.flow_seen,
                "lost_request_rounds": fold.lost_request_rounds,
            }))
        }
        "turn_trace.fold_rows" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let now_ms = as_int_like(payload.get("now_ms")).unwrap_or(0);
            let pending_event = payload.get("pending_event").filter(|v| v.is_object());
            let pending_sequence = as_int_like(payload.get("pending_sequence"));
            let implicit_now = payload
                .get("implicit_now")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let missing_live_clock = payload
                .get("missing_live_clock")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let live_clock_id = payload.get("live_clock_id").and_then(Value::as_str);
            let live_clock_origin = as_strict_int(payload.get("live_clock_origin"));
            let event_limit = payload
                .get("event_limit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status_history = payload
                .get("status_history")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let status_dropped_count =
                as_int_like(payload.get("status_dropped_count")).unwrap_or(0);
            let want_ledger = payload
                .get("want_ledger")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let phase_rules =
                parse_string_map(payload.get("phase_rules"), default_phase_trace_rule());
            let phase_close_types = parse_string_set(
                payload.get("phase_close_types"),
                default_span_overlap_close_types(),
            );
            let startup_stages =
                parse_string_map(payload.get("startup_stages"), default_startup_stages());
            let tool_budgets =
                parse_budget_table(payload.get("tool_budgets"), default_tool_budgets_ms());
            let kind_budgets =
                parse_budget_table(payload.get("kind_budgets"), default_kind_budgets_ms());

            Ok(fold_rows(
                task_id,
                rows,
                now_ms,
                pending_event,
                pending_sequence,
                implicit_now,
                missing_live_clock,
                live_clock_id,
                live_clock_origin,
                event_limit,
                status_history,
                status_dropped_count,
                want_ledger,
                phase_rules,
                phase_close_types,
                startup_stages,
                tool_budgets,
                kind_budgets,
            ))
        }
        "turn_trace.safe_nonnegative_int" => {
            let def = as_int_like(payload.get("default")).unwrap_or(0);
            Ok(Value::from(safe_nonnegative_int(payload.get("value"), def)))
        }
        "turn_trace.safe_seconds_to_ms" => {
            let def = as_f64_nonbool(payload.get("default")).unwrap_or(0.0);
            Ok(Value::from(safe_seconds_to_ms(payload.get("value"), def)))
        }
        _ => {
            if let Some(res) = crate::deep_trace_replay_inspector::dispatch_turn_trace(op, payload)?
            {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown turn_trace op: {op}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_ledger_respects_priority() {
        let spans = vec![
            json!({"kind": "llm", "tStart": 0, "tEnd": 100}),
            json!({"kind": "retry_wait", "tStart": 20, "tEnd": 50}),
            json!({"kind": "approval_wait", "tStart": 40, "tEnd": 60}),
        ];
        let summary = disjoint_summary_from_attribution(&spans, 0, 120, None);
        assert_eq!(summary["approvalWaitMs"], 20);
        assert_eq!(summary["waitMs"], 20);
        assert_eq!(summary["retryWaitMs"], 20);
        assert_eq!(summary["llmMs"], 60);
        assert_eq!(summary["unattributedMs"], 20);
    }

    #[test]
    fn basic_round_and_tool_fold_sums_to_total() {
        let rows = vec![
            json!({"event_id": 0, "type": "round_start", "ts_ms": 100, "payload": {"type": "round_start", "roundNum": 1}}),
            json!({"event_id": 1, "type": "delta", "ts_ms": 120, "payload": {}}),
            json!({"event_id": 2, "type": "round_end", "ts_ms": 150, "payload": {"type": "round_end", "roundNum": 1, "reason": "tools"}}),
            json!({"event_id": 3, "type": "tool_start", "ts_ms": 155, "payload": {"type": "tool_start", "roundNum": 1, "toolCallId": "c1", "toolName": "read_files"}}),
            json!({"event_id": 4, "type": "tool_result", "ts_ms": 175, "payload": {"type": "tool_result", "roundNum": 1, "toolCallId": "c1", "status": "done"}}),
            json!({"event_id": 5, "type": "done", "ts_ms": 200, "payload": {"type": "done"}}),
        ];
        let res = fold_rows(
            "t-1",
            rows,
            200,
            None,
            None,
            false,
            false,
            None,
            None,
            false,
            None,
            0,
            true,
            default_phase_trace_rule(),
            default_span_overlap_close_types(),
            default_startup_stages(),
            default_tool_budgets_ms(),
            default_kind_budgets_ms(),
        );
        let doc = &res["document"];
        assert_eq!(doc["status"], "done");
        assert_eq!(doc["totalMs"], 100);
        assert_eq!(doc["coverage"], "full");
        let s = &doc["summary"];
        let sum = s["llmMs"].as_i64().unwrap()
            + s["toolMs"].as_i64().unwrap()
            + s["waitMs"].as_i64().unwrap()
            + s["compactionMs"].as_i64().unwrap()
            + s["approvalWaitMs"].as_i64().unwrap()
            + s["flowStepMs"].as_i64().unwrap()
            + s["orchestrationMs"].as_i64().unwrap()
            + s["unattributedMs"].as_i64().unwrap();
        assert_eq!(sum, 100);
    }
}
