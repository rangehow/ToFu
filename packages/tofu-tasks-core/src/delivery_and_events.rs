//! Pure-Rust event invariants, event folding, conversation delivery policy,
//! mailbox input receipts, delivery profiler metrics, tool explicit delivery,
//! project guidance planning/history scanning, command controls merge/readiness,
//! snapshot history source guard validation, and workspace root binding math.
//!
//! Direct port of:
//! - `lib/tasks_pkg/event_invariants.py`
//! - `lib/tasks_pkg/event_fold.py`
//! - `lib/tasks_pkg/conversation_delivery.py`
//! - `lib/tasks_pkg/message_input_receipts.py`
//! - `lib/tasks_pkg/event_delivery_profile_metrics.py` + `event_delivery_profile.py` helpers
//! - `lib/tasks_pkg/tool_delivery.py`
//! - `lib/tasks_pkg/project_guidance.py`
//! - `lib/tasks_pkg/command_controls.py` + `command_control_runtime.py`
//! - `lib/tasks_pkg/request_inspector_history.py`
//! - `lib/tasks_pkg/workspace_binding.py`

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::request_inspector::canonical_json;

const BLOCK_PREFIX: &str = "project_scoped_rules";
const CARRIER_MARK: &str = "<!-- tofu-context:project_scoped_rules";
const LEGACY_NOTE: &str = "Superseded: project guidance now arrives as one project_scoped_rules_<id> block per rule file; this combined snapshot is historical.";

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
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

fn val_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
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

fn as_strict_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        _ => None,
    }
}

fn format_py_list(vals: &[Value]) -> String {
    let parts: Vec<String> = vals
        .iter()
        .map(|v| match v {
            Value::Null => "None".to_string(),
            Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
            Value::String(s) => format!("'{s}'"),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  1. event_invariants.py
// ═══════════════════════════════════════════════════════════════════════════════

fn event_payload(row: &Value) -> Option<&Map<String, Value>> {
    let obj = row.as_object()?;
    if let Some(p) = obj.get("payload").and_then(Value::as_object) {
        Some(p)
    } else {
        Some(obj)
    }
}

fn snapshot_round_num(payload: &Map<String, Value>) -> Option<Value> {
    if let Some(ref_obj) = payload.get("inspectorRef").and_then(Value::as_object) {
        if let Some(rn) = ref_obj.get("roundNum") {
            if !rn.is_null() {
                return Some(rn.clone());
            }
        }
    }
    payload.get("roundNum").filter(|v| !v.is_null()).cloned()
}

pub fn check_event_log_invariants_core(events: &[Value], allow_open_tail: bool) -> Vec<Value> {
    let mut violations: Vec<Value> = Vec::new();

    // seq monotonicity over rows carrying event_id
    let mut last_event_id: Option<i64> = None;
    for row in events {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if let Some(eid_val) = obj.get("event_id") {
            if !eid_val.is_null() {
                if let Some(event_id) = as_int_like(Some(eid_val)) {
                    if let Some(prev) = last_event_id {
                        if event_id <= prev {
                            violations.push(json!({
                                "rule": "seq-regression",
                                "detail": format!("event_id {event_id} follows {prev}"),
                            }));
                        }
                    }
                    last_event_id = Some(event_id);
                }
            }
        }
    }

    let mut open_round: Option<Value> = None;
    let mut open_tools: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut open_spans: BTreeSet<String> = BTreeSet::new();
    let mut request_rounds: Vec<Value> = Vec::new();
    let mut evidence_rounds: HashSet<String> = HashSet::new();

    for row in events {
        let Some(payload) = event_payload(row) else {
            continue;
        };
        let etype = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match etype {
            "round_start" => {
                let rn = payload.get("roundNum").cloned().unwrap_or(Value::Null);
                if let Some(ref cur) = open_round {
                    violations.push(json!({
                        "rule": "round-pairing",
                        "detail": format!(
                            "round_start(roundNum={}) while round {} is still open",
                            value_to_py_str(&rn),
                            value_to_py_str(cur)
                        ),
                    }));
                }
                open_round = if rn.is_null() { None } else { Some(rn) };
            }
            "round_end" => {
                let rn = payload.get("roundNum").cloned().unwrap_or(Value::Null);
                match &open_round {
                    None => {
                        violations.push(json!({
                            "rule": "round-pairing",
                            "detail": format!(
                                "round_end(roundNum={}) with no open round",
                                value_to_py_str(&rn)
                            ),
                        }));
                    }
                    Some(cur) if cur != &rn => {
                        violations.push(json!({
                            "rule": "round-pairing",
                            "detail": format!(
                                "round_end(roundNum={}) closes open round {}",
                                value_to_py_str(&rn),
                                value_to_py_str(cur)
                            ),
                        }));
                    }
                    _ => {}
                }
                open_round = None;
            }
            "tool_start" => {
                if let Some(cid_val) = payload.get("toolCallId").filter(|v| is_truthy(Some(v))) {
                    let cid = value_to_py_str(cid_val);
                    let rn = payload.get("roundNum").cloned().unwrap_or(Value::Null);
                    open_tools.entry(cid).or_default().push(rn);
                }
            }
            "tool_complete" => {
                if let Some(cid_val) = payload.get("toolCallId").filter(|v| is_truthy(Some(v))) {
                    let cid = value_to_py_str(cid_val);
                    if let Some(list) = open_tools.get_mut(&cid) {
                        if !list.is_empty() {
                            list.remove(0);
                            if list.is_empty() {
                                open_tools.remove(&cid);
                            }
                        }
                    }
                }
            }
            "model_request_start" => {
                if let Some(sp_val) = payload.get("spanId").filter(|v| is_truthy(Some(v))) {
                    open_spans.insert(value_to_py_str(sp_val));
                }
                request_rounds.push(payload.get("roundNum").cloned().unwrap_or(Value::Null));
            }
            "model_request_complete" => {
                if let Some(sp_val) = payload.get("spanId").filter(|v| is_truthy(Some(v))) {
                    open_spans.remove(&value_to_py_str(sp_val));
                }
            }
            "messages_snapshot"
                if payload.get("kind").and_then(Value::as_str) == Some("request") =>
            {
                if let Some(rn) = snapshot_round_num(payload) {
                    evidence_rounds.insert(canonical_json(&rn));
                }
            }
            _ => {}
        }
    }

    if !allow_open_tail {
        if let Some(cur) = open_round {
            violations.push(json!({
                "rule": "round-pairing",
                "detail": format!("round {} still open at end of log", value_to_py_str(&cur)),
            }));
        }
        for (call_id, occurrences) in open_tools {
            violations.push(json!({
                "rule": "tool-settlement",
                "detail": format!(
                    "toolCallId {call_id} has {} unsettled occurrence(s) (rounds {})",
                    occurrences.len(),
                    format_py_list(&occurrences)
                ),
            }));
        }
        for span in open_spans {
            violations.push(json!({
                "rule": "model-span-settlement",
                "detail": format!("model_request spanId {span} never completed"),
            }));
        }
    }

    for rn in request_rounds {
        if rn.is_null() {
            continue;
        }
        if !evidence_rounds.contains(&canonical_json(&rn)) {
            violations.push(json!({
                "rule": "request-evidence",
                "detail": format!(
                    "model_request_start at roundNum={} has no messages_snapshot(kind='request') for that round — the outbound request is not reconstructible from the log",
                    value_to_py_str(&rn)
                ),
            }));
        }
    }

    violations
}

// ═══════════════════════════════════════════════════════════════════════════════
//  2. event_fold.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn fold_text_from_events(events: &[Value]) -> (String, String) {
    let mut content = String::new();
    let mut thinking = String::new();
    for ev in events {
        let Some(payload) = event_payload(ev) else {
            continue;
        };
        let etype = payload.get("type").and_then(Value::as_str).unwrap_or("");
        if etype == "delta" {
            if let Some(c) = payload.get("content").and_then(Value::as_str) {
                if !c.is_empty() {
                    content.push_str(c);
                }
            }
            if let Some(th) = payload.get("thinking").and_then(Value::as_str) {
                if !th.is_empty() {
                    thinking.push_str(th);
                }
            }
        } else if matches!(etype, "delta_reset" | "retry_reset") {
            content.clear();
            thinking.clear();
        }
    }
    (content, thinking)
}

pub fn fold_cold_state_resolve(
    events: &[Value],
    folded_c: &str,
    folded_t: &str,
    checkpoint_content: &str,
    checkpoint_thinking: &str,
    checkpoint_epoch: i64,
    event_limit: usize,
) -> Value {
    let mut event_epoch = 0i64;
    let mut event_ids: Vec<i64> = Vec::new();
    for ev in events {
        if let Some(payload) = event_payload(ev) {
            if let Some(ep) = as_int_like(payload.get("contentEpoch")) {
                event_epoch = event_epoch.max(ep);
            }
        }
        if let Some(eid) = ev.as_object().and_then(|o| o.get("event_id")) {
            if !eid.is_null() {
                if let Some(n) = as_int_like(Some(eid)) {
                    event_ids.push(n);
                }
            }
        }
    }
    let contiguous = event_ids
        .iter()
        .enumerate()
        .all(|(idx, &v)| v == idx as i64);
    let log_complete = events.len() < event_limit && event_ids.len() == events.len() && contiguous;
    if event_epoch > checkpoint_epoch {
        if log_complete {
            return json!({
                "content": folded_c,
                "thinking": folded_t,
                "epoch": event_epoch,
                "incomplete_newer_epoch": false,
                "first_event_id": event_ids.first().copied(),
                "last_event_id": event_ids.last().copied(),
                "event_epoch": event_epoch,
            });
        }
        return json!({
            "content": checkpoint_content,
            "thinking": checkpoint_thinking,
            "epoch": checkpoint_epoch,
            "incomplete_newer_epoch": true,
            "first_event_id": event_ids.first().copied(),
            "last_event_id": event_ids.last().copied(),
            "event_epoch": event_epoch,
        });
    }
    let content = if folded_c.chars().count() >= checkpoint_content.chars().count() {
        folded_c
    } else {
        checkpoint_content
    };
    let thinking = if folded_t.chars().count() >= checkpoint_thinking.chars().count() {
        folded_t
    } else {
        checkpoint_thinking
    };
    json!({
        "content": content,
        "thinking": thinking,
        "epoch": checkpoint_epoch.max(event_epoch),
        "incomplete_newer_epoch": false,
        "first_event_id": event_ids.first().copied(),
        "last_event_id": event_ids.last().copied(),
        "event_epoch": event_epoch,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  3. conversation_delivery.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn conversation_delivery_state(
    conv_id: &str,
    has_user_id: bool,
    no_saved_conv: bool,
    storage_free: bool,
    is_child: bool,
    has_poll: bool,
) -> Value {
    let available =
        !conv_id.is_empty() && has_user_id && !no_saved_conv && !storage_free && !is_child;
    let completion_conv_id = if available { conv_id } else { "" };
    let delivery = if available {
        "conversation"
    } else if !has_poll {
        "none"
    } else if is_child {
        "poll"
    } else {
        "run"
    };
    json!({
        "available": available,
        "conversation_id": completion_conv_id,
        "delivery": delivery,
    })
}

pub fn polled_command_delivery(
    task_id: &str,
    completion_conv_id: &str,
    task_delivery: &str,
    command: &Value,
) -> &'static str {
    let cmd_conv = command.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let cmd_status = command
        .get("delivery_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !completion_conv_id.is_empty()
        && cmd_conv == completion_conv_id
        && cmd_status != "not_applicable"
    {
        return "conversation";
    }
    let launch_task_id = command
        .get("launch_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if cmd_status == "not_applicable" && launch_task_id == task_id && task_delivery == "run" {
        return "run";
    }
    "poll"
}

fn targets_own_conversation(task_conv_id: &str, fn_name: &str, fn_args: &Value) -> bool {
    if fn_name != "schedule_create" {
        return false;
    }
    if fn_args.get("task_type").and_then(Value::as_str) != Some("agent") {
        return false;
    }
    let target = val_str_or_empty(fn_args.get("target_conv_id"));
    let target = target.trim();
    !target.is_empty() && (target == "current" || target == task_conv_id)
}

pub fn deferred_completion_refusal_parts(
    no_saved_conv: bool,
    has_conv_delivery: bool,
    is_child: bool,
    task_conv_id: &str,
    fn_name: &str,
    fn_args: &Value,
    auto_bg_after_s: &Value,
) -> Value {
    if no_saved_conv {
        let code = "no_saved_conversation";
        let reason = "This request has no saved conversation";
        if fn_name == "spawn_agents"
            || (fn_name == "manage_agents"
                && fn_args.get("action").and_then(Value::as_str) == Some("assign"))
        {
            let outcome = if fn_name == "spawn_agents" {
                "No agent was created."
            } else {
                "Nothing was assigned; the agent stays idle."
            };
            return json!({
                "code": code,
                "message": format!("{reason}, so sub-agents cannot run: their runs register in, and report into, a saved conversation. {outcome}"),
                "next_action": "Do the work directly in this request with your own tools; nothing started here may outlive the response.",
            });
        }
        if fn_name == "run_command" && is_truthy(fn_args.get("background")) {
            let secs = value_to_py_str(auto_bg_after_s);
            return json!({
                "code": code,
                "message": format!("{reason}, so a background command would outlive the response. No command ran."),
                "next_action": format!(
                    "Run it again without `background`; its result returns in this request. A command still running after {secs} s returns a `bg_*` handle that `poll` waits on, and it is stopped when the response ends."
                ),
            });
        }
        if fn_name == "timer_create" {
            return json!({
                "code": code,
                "message": format!("{reason}, so a timer would have no conversation to continue when it fires. No timer was created."),
                "next_action": "Check readiness within this request instead, for example with `run_command`, and continue once the condition holds.",
            });
        }
        if fn_name == "await_device" {
            return json!({
                "code": code,
                "message": format!("{reason}, so a device-online wake would have no conversation to continue. No wait was registered."),
                "next_action": "Run the device work in a request while the device is online, or from a saved conversation that can wait for it.",
            });
        }
        if targets_own_conversation(task_conv_id, fn_name, fn_args) {
            return json!({
                "code": code,
                "message": format!("{reason}, so a scheduled agent turn cannot target this request. No job was created."),
                "next_action": "Pass an existing conversation ID as `target_conv_id`, or create a command, python or prompt job.",
            });
        }
        return Value::Null;
    }

    if has_conv_delivery {
        return Value::Null;
    }

    let code = "no_conversation_turn";
    let reason = if is_child {
        "This agent runs inside its parent's conversation without owning a turn there"
    } else {
        "This task has no conversation of its own"
    };
    if fn_name == "timer_create" {
        let mut next_action = format!(
            "Check readiness within this {} instead, for example with `run_command` (or `poll` with `wait_s` for a background command), and continue once the condition holds.",
            if is_child { "run" } else { "task" }
        );
        if is_child {
            next_action.push_str(
                " If the wait must outlive this run, report the condition in your result so the parent can create the timer.",
            );
        }
        return json!({
            "code": code,
            "message": format!("{reason}, so a timer would have nothing to continue when it fires. No timer was created."),
            "next_action": next_action,
        });
    }
    if fn_name == "await_device" {
        return json!({
            "code": code,
            "message": format!("{reason}, so a device-online wake would have nothing to continue. No wait was registered."),
            "next_action": if is_child {
                "Report the device dependency in your result so the parent can wait for the device."
            } else {
                "Run the device work while the device is online."
            },
        });
    }
    if targets_own_conversation(task_conv_id, fn_name, fn_args) {
        return json!({
            "code": code,
            "message": format!("{reason}, so a scheduled agent turn cannot target it. No job was created."),
            "next_action": format!(
                "{} existing conversation ID as `target_conv_id`, or create a command, python or prompt job.",
                if is_child {
                    "Report the job in your result so the parent can create it, pass another"
                } else {
                    "Pass an"
                }
            ),
        });
    }
    Value::Null
}

// ═══════════════════════════════════════════════════════════════════════════════
//  4. message_input_receipts.py
// ═══════════════════════════════════════════════════════════════════════════════

fn re_diagnostic_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.:-]{1,256}$").expect("valid diagnostic regex"))
}

pub fn diagnostic_id(value: &Value) -> String {
    match value {
        Value::String(s) if re_diagnostic_id().is_match(s) => s.clone(),
        _ => "-".to_string(),
    }
}

pub fn mailbox_log_fields(owner: &Value, conversation: &Value, run: &Value) -> Value {
    let user_id = match as_strict_int(Some(owner)) {
        Some(v) if v > 0 => Value::from(v),
        _ => Value::String("-".to_string()),
    };
    json!({
        "user_id": user_id,
        "conversation_id": diagnostic_id(conversation),
        "swarm_run_id": diagnostic_id(run),
    })
}

pub fn historical_swarm_context(messages: &[Value], has_binding: bool) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            if !has_binding {
                if let Some(mut obj) = m.as_object().cloned() {
                    obj.remove("_swarmMessageIds");
                    obj.remove("_swarmMessageMailbox");
                    return Value::Object(obj);
                }
            }
            m.clone()
        })
        .collect()
}

pub fn remember_witnesses(messages: &[Value]) -> Vec<Value> {
    let mut witnesses: Vec<Value> = Vec::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let content_str = match obj.get("content") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
            Some(Value::Array(arr)) => arr
                .last()
                .and_then(Value::as_object)
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            _ => None,
        };
        let Some(text) = content_str else {
            continue;
        };
        for &(family, id_key, mb_key) in &[
            ("swarm", "_swarmMessageIds", "_swarmMessageMailbox"),
            ("project", "_projectMessageIds", "_projectMailbox"),
        ] {
            if let Some(ids) = obj.get(id_key).and_then(Value::as_array) {
                if !ids.is_empty() {
                    witnesses.push(json!({
                        "family": family,
                        "ids": ids,
                        "text": text,
                        "mailbox": obj.get(mb_key).cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    witnesses
}

fn witness_signature(w: &Value) -> String {
    let family = w.get("family").cloned().unwrap_or(Value::Null);
    let mailbox = w.get("mailbox").cloned().unwrap_or(Value::Null);
    let ids = w.get("ids").cloned().unwrap_or(Value::Array(Vec::new()));
    let text = w.get("text").cloned().unwrap_or(Value::Null);
    canonical_json(&json!([family, mailbox, ids, text]))
}

pub fn partition_witnesses(
    witnesses: &[Value],
    consumed_sigs: &HashSet<String>,
    pending_project: &HashSet<String>,
    pending_swarm: &HashSet<String>,
) -> Value {
    if consumed_sigs.is_empty() {
        return json!({"scan": witnesses, "carried": []});
    }
    let mut scan: Vec<Value> = Vec::new();
    let mut carried: Vec<Value> = Vec::new();
    for w in witnesses {
        let sig = witness_signature(w);
        let fam = w.get("family").and_then(Value::as_str).unwrap_or("");
        let pending_set = if fam == "project" {
            pending_project
        } else {
            pending_swarm
        };
        let has_pending = w.get("ids").and_then(Value::as_array).is_some_and(|ids| {
            ids.iter()
                .any(|id| pending_set.contains(&canonical_json(id)))
        });
        if consumed_sigs.contains(&sig) && !has_pending {
            carried.push(w.clone());
        } else {
            scan.push(w.clone());
        }
    }
    json!({"scan": scan, "carried": carried})
}

fn collect_body_strings<'a>(val: &'a Value, out: &mut Vec<&'a str>) {
    match val {
        Value::String(s) => out.push(s.as_str()),
        Value::Object(map) => {
            for &key in &[
                "content",
                "text",
                "parts",
                "messages",
                "input",
                "instructions",
                "system",
                "prompt",
            ] {
                if let Some(v) = map.get(key) {
                    collect_body_strings(v, out);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_body_strings(item, out);
            }
        }
        _ => {}
    }
}

pub fn scan_body_witnesses(scan: &[Value], body: &Value) -> Value {
    if scan.is_empty() {
        return json!({
            "matched": {"swarm": [], "project": []},
            "found": [],
        });
    }
    let mut strings: Vec<&str> = Vec::new();
    collect_body_strings(body, &mut strings);
    let exact: HashSet<&str> = strings.iter().copied().collect();

    let mut found_idx: Vec<bool> = vec![false; scan.len()];
    let mut residual: Vec<usize> = Vec::new();
    for (i, w) in scan.iter().enumerate() {
        let txt = w.get("text").and_then(Value::as_str).unwrap_or("");
        if exact.contains(txt) {
            found_idx[i] = true;
        } else {
            residual.push(i);
        }
    }
    for &text in strings.iter().rev() {
        if residual.is_empty() {
            break;
        }
        let mut next_res: Vec<usize> = Vec::new();
        for idx in residual {
            let needle = scan[idx].get("text").and_then(Value::as_str).unwrap_or("");
            if text.contains(needle) {
                found_idx[idx] = true;
            } else {
                next_res.push(idx);
            }
        }
        residual = next_res;
    }

    let mut found: Vec<Value> = Vec::new();
    let mut swarm_ids: Vec<Value> = Vec::new();
    let mut project_ids: Vec<Value> = Vec::new();
    let mut swarm_seen: HashSet<String> = HashSet::new();
    let mut project_seen: HashSet<String> = HashSet::new();

    for (i, w) in scan.iter().enumerate() {
        if !found_idx[i] {
            continue;
        }
        found.push(w.clone());
        let fam = w.get("family").and_then(Value::as_str).unwrap_or("");
        if let Some(ids) = w.get("ids").and_then(Value::as_array) {
            for id in ids {
                let k = canonical_json(id);
                if fam == "swarm" {
                    if swarm_seen.insert(k) {
                        swarm_ids.push(id.clone());
                    }
                } else if fam == "project" && project_seen.insert(k) {
                    project_ids.push(id.clone());
                }
            }
        }
    }

    json!({
        "matched": {"swarm": swarm_ids, "project": project_ids},
        "found": found,
    })
}

pub fn record_consumed_sigs(
    witnesses: &[Value],
    prev_consumed: &HashSet<String>,
    found: &[Value],
    verified: &Value,
) -> Vec<String> {
    let current: HashSet<String> = witnesses.iter().map(witness_signature).collect();
    let mut consumed: BTreeSet<String> = prev_consumed
        .iter()
        .filter(|s| current.contains(s.as_str()))
        .cloned()
        .collect();
    for w in found {
        let fam = w.get("family").and_then(Value::as_str).unwrap_or("");
        let verified_set: HashSet<String> = verified
            .get(fam)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(canonical_json).collect())
            .unwrap_or_default();
        let all_verified = w.get("ids").and_then(Value::as_array).is_some_and(|ids| {
            ids.iter()
                .all(|id| verified_set.contains(&canonical_json(id)))
        });
        if all_verified {
            consumed.insert(witness_signature(w));
        }
    }
    consumed.into_iter().collect()
}

// ═══════════════════════════════════════════════════════════════════════════════
//  5. event_delivery_profile_metrics.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn build_delivery_profile_metrics(
    profile: &Value,
    anchors: &[String],
    attempt_outcomes: &[String],
) -> Value {
    let prefix = "tofu_task_event_delivery_profile";
    let enabled = is_truthy(profile.get("enabled"));
    let available = profile.get("available") != Some(&Value::Bool(false));
    let mut gauges: Vec<Value> = vec![
        json!({
            "name": format!("{prefix}_enabled"),
            "help": "Opt-in delivery wall-clock sampling enabled",
            "samples": [{"labels": {}, "value": i64::from(enabled)}],
        }),
        json!({
            "name": format!("{prefix}_available"),
            "help": "Delivery profile snapshot available",
            "samples": [{"labels": {}, "value": i64::from(available)}],
        }),
    ];
    let mut counters: Vec<Value> = Vec::new();
    let mut histogram_lines: Vec<String> = Vec::new();
    let mut trailing_gauges: Vec<Value> = Vec::new();

    if !enabled || !available {
        return json!({
            "enabled_gauges": gauges,
            "counters": counters,
            "gauges": [],
            "attempt_counters": [],
            "attempt_max_gauge": Value::Null,
            "histogram_lines": histogram_lines,
            "stage_max_gauge": Value::Null,
        });
    }

    for &key in &[
        "seenBatches",
        "selectedBatches",
        "completedSamples",
        "invalidClocks",
        "observerErrors",
        "failedPersistenceRounds",
        "barrierErrors",
        "acceptedFrameAnchors",
        "acknowledgedFrameAnchors",
        "failedAttempts",
        "publishErrors",
    ] {
        let v = profile.get(key).cloned().unwrap_or_else(|| json!(0));
        counters.push(json!({
            "name": format!("{prefix}_{key}_total"),
            "help": format!("Delivery profile {key}"),
            "samples": [{"labels": {}, "value": v}],
        }));
    }

    let mut mid_gauges: Vec<Value> = Vec::new();
    for &key in &[
        "sampleEvery",
        "activeSamples",
        "activeFrameAnchors",
        "peakFrameAnchors",
        "metadataBytes",
    ] {
        let v = profile.get(key).cloned().unwrap_or_else(|| json!(0));
        mid_gauges.push(json!({
            "name": format!("{prefix}_{key}"),
            "help": format!("Delivery profile {key}"),
            "samples": [{"labels": {}, "value": v}],
        }));
    }

    let ao_map = profile.get("attemptOutcomes").and_then(Value::as_object);
    let mut attempt_counters: Vec<Value> = Vec::new();
    for &(metric, field, div) in &[
        ("attempts_total", "count", 1.0_f64),
        ("attempt_seconds_total", "totalNanos", 1_000_000_000.0_f64),
    ] {
        let samples: Vec<Value> = attempt_outcomes
            .iter()
            .map(|name| {
                let raw = ao_map
                    .and_then(|m| m.get(name))
                    .and_then(Value::as_object)
                    .and_then(|r| r.get(field))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                json!({"labels": {"outcome": name}, "value": raw / div})
            })
            .collect();
        attempt_counters.push(json!({
            "name": format!("{prefix}_{metric}"),
            "help": "Sampled persistence attempts including failures",
            "samples": samples,
        }));
    }

    let max_samples: Vec<Value> = attempt_outcomes
        .iter()
        .map(|name| {
            let raw = ao_map
                .and_then(|m| m.get(name))
                .and_then(Value::as_object)
                .and_then(|r| r.get("maxNanos"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            json!({"labels": {"outcome": name}, "value": raw / 1_000_000_000.0})
        })
        .collect();
    let attempt_max_gauge = json!({
        "name": format!("{prefix}_attempt_max_seconds"),
        "help": "Maximum sampled attempt duration by fixed outcome",
        "samples": max_samples,
    });

    let hist_name = format!("{prefix}_stage_seconds");
    histogram_lines.push(format!(
        "# HELP {hist_name} Sampled callback wall time; nested stages must not be summed"
    ));
    histogram_lines.push(format!("# TYPE {hist_name} histogram"));
    let stages_map = profile.get("stages").and_then(Value::as_object);
    let mut stage_max_samples: Vec<Value> = Vec::new();
    for stage in anchors {
        let Some(row) = stages_map
            .and_then(|m| m.get(stage))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let mut count = 0i64;
        if let Some(buckets) = row.get("log2NanosHistogram").and_then(Value::as_array) {
            for (bucket, amt) in buckets.iter().enumerate() {
                count += as_int_like(Some(amt)).unwrap_or(0);
                let ceiling = if bucket == 63 {
                    "+Inf".to_string()
                } else {
                    let secs = (1u64 << bucket) as f64 / 1_000_000_000.0;
                    format_py_float(secs)
                };
                histogram_lines.push(format!(
                    "{hist_name}_bucket{{stage=\"{stage}\",le=\"{ceiling}\"}} {count}"
                ));
            }
        }
        let row_count = as_int_like(row.get("count")).unwrap_or(0);
        let row_total =
            row.get("totalNanos").and_then(Value::as_f64).unwrap_or(0.0) / 1_000_000_000.0;
        histogram_lines.push(format!(
            "{hist_name}_count{{stage=\"{stage}\"}} {row_count}"
        ));
        histogram_lines.push(format!(
            "{hist_name}_sum{{stage=\"{stage}\"}} {}",
            format_py_float(row_total)
        ));
        let max_nanos = row.get("maxNanos").and_then(Value::as_f64).unwrap_or(0.0);
        stage_max_samples.push(json!({
            "labels": {"stage": stage},
            "value": max_nanos / 1_000_000_000.0,
        }));
    }

    trailing_gauges.push(json!({
        "name": format!("{prefix}_stage_max_seconds"),
        "help": "Maximum observed sampled wall time",
        "samples": stage_max_samples,
    }));

    // keep gauges ordered for caller
    gauges.extend(mid_gauges);
    json!({
        "enabled_gauges": &gauges[..2],
        "counters": counters,
        "gauges": &gauges[2..],
        "attempt_counters": attempt_counters,
        "attempt_max_gauge": attempt_max_gauge,
        "histogram_lines": histogram_lines,
        "stage_max_gauge": trailing_gauges[0],
    })
}

fn format_py_float(v: f64) -> String {
    if v == 0.0 {
        return "0.0".to_string();
    }
    let s = v.to_string();
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{s}.0")
    } else {
        s
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
//  6. tool_delivery.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn arguments_digest(arguments: &Value) -> String {
    let canon = canonical_json(arguments);
    hex::encode(Sha256::digest(canon.as_bytes()))
}

pub fn sole_call(message: &Value, call_id: &str, name: &str, digest: &str) -> bool {
    let Some(obj) = message.as_object() else {
        return false;
    };
    let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) else {
        return false;
    };
    if calls.len() != 1 {
        return false;
    }
    let Some(call) = calls[0].as_object() else {
        return false;
    };
    let Some(func) = call.get("function").and_then(Value::as_object) else {
        return false;
    };
    if call.get("id").and_then(Value::as_str) != Some(call_id)
        || func.get("name").and_then(Value::as_str) != Some(name)
    {
        return false;
    }
    let args_val = match func.get("arguments") {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(v) => v,
            Err(_) => return false,
        },
        Some(v) => v.clone(),
        None => return false,
    };
    if !args_val.is_object() {
        return false;
    }
    arguments_digest(&args_val) == digest
}

// ═══════════════════════════════════════════════════════════════════════════════
//  7. project_guidance.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn rule_block_id(path: &str) -> String {
    let depth = Path::new(path).components().count().min(99);
    let digest = hex::encode(Sha256::digest(path.as_bytes()));
    format!("{BLOCK_PREFIX}_{depth:02}{}", &digest[..14])
}

pub fn status_note(path: &str, status: &str) -> String {
    let scope = Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let suffix = match status {
        "deleted" => format!("deleted; its earlier text no longer applies within {scope}."),
        "outside_roots" => {
            "outside the current workspace roots; its earlier text no longer applies.".to_string()
        }
        "unreadable" => {
            format!("could not be re-read; its earlier text no longer applies within {scope}.")
        }
        "empty" => format!("now empty; no rules from it apply within {scope}."),
        _ => String::new(),
    };
    format!("Source: {path} — {suffix}")
}

fn re_span_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"<!-- tofu-context:(project_scoped_rules(?:_[0-9a-f]{16})?):start -->")
            .expect("valid span start regex")
    })
}

fn re_source_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^Source: (.+)$").expect("valid source line regex"))
}

fn re_legacy_sources() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^Project Intelligence — [^\n]*\nSource: (.+)$")
            .expect("valid legacy sources regex")
    })
}

fn re_outer_envelope() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"<system-reminder>\n\[Context authority: [^\]\n]+; \d+ context blocks\]\n\s*</system-reminder>",
        )
        .expect("valid outer envelope regex")
    })
}

fn carrier_texts(message: &Value) -> Vec<String> {
    let Some(obj) = message.as_object() else {
        return Vec::new();
    };
    if !is_truthy(obj.get("_contextComposer")) {
        return Vec::new();
    }
    let mut out = Vec::new();
    match obj.get("content") {
        Some(Value::String(s)) => {
            if s.contains(CARRIER_MARK) {
                out.push(s.clone());
            }
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                let text = match part {
                    Value::Object(m) => m.get("text").and_then(Value::as_str),
                    Value::String(s) => Some(s.as_str()),
                    _ => None,
                };
                if let Some(s) = text {
                    if s.contains(CARRIER_MARK) {
                        out.push(s.to_string());
                    }
                }
            }
        }
        _ => {}
    }
    out
}

pub fn history_sources(messages: &[Value]) -> Vec<String> {
    // Preserve insertion order of latest map using Vec + HashMap
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, String> = HashMap::new();
    let start_re = re_span_start();
    for msg in messages {
        for text in carrier_texts(msg) {
            let mut cursor = 0usize;
            while cursor < text.len() {
                let Some(m) = start_re.find(&text[cursor..]) else {
                    break;
                };
                let abs_start = cursor + m.start();
                let abs_after_start = cursor + m.end();
                let caps = start_re.captures(&text[abs_start..abs_after_start]);
                let Some(block_id) = caps.and_then(|c| c.get(1)).map(|g| g.as_str().to_string())
                else {
                    cursor = abs_after_start;
                    continue;
                };
                let end_marker = format!("<!-- tofu-context:{block_id}:end -->");
                if let Some(rel_end) = text[abs_after_start..].find(&end_marker) {
                    let body = text[abs_after_start..abs_after_start + rel_end].to_string();
                    if !latest.contains_key(&block_id) {
                        order.push(block_id.clone());
                    }
                    latest.insert(block_id, body);
                    cursor = abs_after_start + rel_end + end_marker.len();
                } else {
                    cursor = abs_after_start;
                }
            }
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut sources: Vec<String> = Vec::new();
    for block_id in order {
        let Some(body) = latest.get(&block_id) else {
            continue;
        };
        if block_id == BLOCK_PREFIX {
            for cap in re_legacy_sources().captures_iter(body) {
                if let Some(p) = cap.get(1) {
                    let s = p.as_str().to_string();
                    if seen.insert(s.clone()) {
                        sources.push(s);
                    }
                }
            }
            continue;
        }
        if let Some(cap) = re_source_line().captures(body) {
            if let Some(line) = cap.get(1) {
                let path = line.as_str().split(" — ").next().unwrap_or("");
                if !path.is_empty()
                    && rule_block_id(path) == block_id
                    && seen.insert(path.to_string())
                {
                    sources.push(path.to_string());
                }
            }
        }
    }
    sources
}

pub fn planned_guidance_texts(
    rules: &Map<String, Value>,
    removed: &Map<String, Value>,
    present: &Map<String, Value>,
    full_rendered: &Map<String, Value>,
    full_digests: &Map<String, Value>,
) -> Map<String, Value> {
    let mut ids: HashMap<String, String> = HashMap::new();
    for path in rules.keys() {
        ids.insert(path.clone(), rule_block_id(path));
    }
    let mut in_history: HashSet<String> = HashSet::new();
    for (path, text_val) in full_rendered {
        let text = text_val.as_str().unwrap_or("");
        if text.is_empty() {
            continue;
        }
        if let Some(bid) = ids.get(path) {
            if let (Some(pres_h), Some(dig_h)) = (
                present.get(bid).and_then(Value::as_str),
                full_digests.get(path).and_then(Value::as_str),
            ) {
                if pres_h == dig_h {
                    in_history.insert(path.clone());
                }
            }
        }
    }
    let mut holders: HashMap<String, String> = HashMap::new();
    for (path, row) in rules {
        let full_text = full_rendered
            .get(path)
            .and_then(Value::as_str)
            .unwrap_or("");
        if full_text.is_empty() {
            continue;
        }
        let h = row
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let replace = match holders.get(&h) {
            None => true,
            Some(prev) => in_history.contains(path) && !in_history.contains(prev),
        };
        if replace {
            holders.insert(h, path.clone());
        }
    }
    let mut texts: Map<String, Value> = Map::new();
    for (path, row) in rules {
        let h = row.get("hash").and_then(Value::as_str).unwrap_or("");
        let holder = holders.get(h);
        let full_text = full_rendered
            .get(path)
            .and_then(Value::as_str)
            .unwrap_or("");
        let bid = &ids[path];
        if full_text.is_empty() {
            if present.contains_key(bid) {
                texts.insert(bid.clone(), Value::String(status_note(path, "empty")));
            }
        } else if holder.map(String::as_str) == Some(path.as_str()) {
            texts.insert(bid.clone(), Value::String(full_text.to_string()));
        } else if let Some(hpath) = holder {
            let scope = row.get("scope").and_then(Value::as_str).unwrap_or("");
            texts.insert(
                bid.clone(),
                Value::String(format!(
                    "Source: {path} — same bytes as {hpath}; that text applies within {scope} too and is not repeated here."
                )),
            );
        }
    }
    for (path, reason_val) in removed {
        let bid = rule_block_id(path);
        if present.contains_key(&bid) {
            let reason = reason_val.as_str().unwrap_or("deleted");
            texts.insert(bid, Value::String(status_note(path, reason)));
        }
    }
    if present.contains_key(BLOCK_PREFIX) {
        texts.insert(
            BLOCK_PREFIX.to_string(),
            Value::String(LEGACY_NOTE.to_string()),
        );
    }
    texts
}

pub fn only_managed_sections(content: &Value, rows: &[Value]) -> bool {
    let mut text = match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.as_object()?.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return false,
    };
    for row in rows {
        let Some(bid) = row
            .as_object()
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        let start_tag = format!("<!-- tofu-context:{bid}:start -->");
        let end_tag = format!("<!-- tofu-context:{bid}:end -->");
        let mut count = 0usize;
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0usize;
        while cursor < text.len() {
            if let Some(rel_s) = text[cursor..].find(&start_tag) {
                let s_idx = cursor + rel_s;
                let after_s = s_idx + start_tag.len();
                if let Some(rel_e) = text[after_s..].find(&end_tag) {
                    out.push_str(&text[cursor..s_idx]);
                    cursor = after_s + rel_e + end_tag.len();
                    count += 1;
                    continue;
                }
            }
            out.push_str(&text[cursor..]);
            break;
        }
        if count != 1 {
            return false;
        }
        text = out;
    }
    let cleaned = re_outer_envelope().replace_all(&text, "");
    cleaned.trim().is_empty()
}

pub fn rules_differ(old: &Map<String, Value>, new: &Map<String, Value>) -> bool {
    if old.len() != new.len() {
        return true;
    }
    for (path, row) in new {
        let Some(old_row) = old.get(path) else {
            return true;
        };
        if row.get("hash") != old_row.get("hash") {
            return true;
        }
    }
    false
}

// ═══════════════════════════════════════════════════════════════════════════════
//  8. command_controls.py & command_control_runtime.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn merge_background_activity(views: &[Value]) -> Value {
    let mut swarms: Vec<Value> = Vec::new();
    let mut seen_swarms: HashSet<String> = HashSet::new();
    let mut bg_cmds: Vec<Value> = Vec::new();
    let mut seen_cmds: HashSet<String> = HashSet::new();

    for view in views {
        if let Some(arr) = view.get("swarms").and_then(Value::as_array) {
            for row in arr {
                let id_key = canonical_json(row.get("swarm_id").unwrap_or(&Value::Null));
                if seen_swarms.insert(id_key) {
                    swarms.push(row.clone());
                }
            }
        }
        if let Some(arr) = view.get("backgroundCommands").and_then(Value::as_array) {
            for row in arr {
                let id_key = canonical_json(row.get("command_id").unwrap_or(&Value::Null));
                if seen_cmds.insert(id_key) {
                    bg_cmds.push(row.clone());
                }
            }
        }
    }
    json!({"swarms": swarms, "backgroundCommands": bg_cmds})
}

pub fn evaluate_command_control_readiness(
    has_service: bool,
    record: &Value,
    host_matches: bool,
) -> Value {
    if !has_service {
        return json!({"state": "ready", "error": "", "endpoint": Value::Null});
    }
    let Some(rec) = record.as_object() else {
        return json!({"state": "unavailable", "error": "The execution owner is unavailable"});
    };
    if rec.is_empty() || !host_matches {
        return json!({"state": "unavailable", "error": "The execution owner is unavailable"});
    }
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "starting" {
        return json!({"state": "starting", "error": ""});
    }
    if state != "ready" {
        return json!({"state": "unavailable", "error": "The execution owner is unavailable"});
    }
    let endpoint = rec.get("commandControl");
    let valid_ep = endpoint.and_then(Value::as_object).is_some_and(|ep| {
        ep.get("serviceId").unwrap_or(&Value::Null) == rec.get("serviceId").unwrap_or(&Value::Null)
    });
    if !valid_ep {
        return json!({"state": "unavailable", "error": "The execution control incarnation differs"});
    }
    json!({"state": "ready", "error": "", "endpoint": endpoint.cloned().unwrap_or(Value::Null)})
}

// ═══════════════════════════════════════════════════════════════════════════════
//  9. request_inspector_history.py & 10. workspace_binding.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn is_event_page_size_error(code: &str, message: &str) -> bool {
    code == "storage_payload_too_large"
        || (code == "database_protocol_error" && message == code)
        || (code == "database_unavailable" && message.contains("event page exceeds 8 MiB"))
}

pub fn validate_source_guard(
    value: &Value,
    expected_contract: &str,
    expected_types: &[Value],
) -> RpcResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(RpcError::value_error("Event source bounds are unavailable"));
    };
    let Some(guard) = obj.get("read_guard").and_then(Value::as_object) else {
        return Err(RpcError::value_error("Event source guard is unavailable"));
    };
    let stamp = guard.get("stamp").and_then(Value::as_str).unwrap_or("");
    let types_match = guard
        .get("types")
        .and_then(Value::as_array)
        .is_some_and(|t| t.as_slice() == expected_types);
    let valid_hex = stamp.len() == 64
        && stamp
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if guard.get("contract").and_then(Value::as_str) != Some(expected_contract)
        || !types_match
        || !valid_hex
    {
        return Err(RpcError::value_error("Event source guard is unavailable"));
    }
    let retained = as_strict_int(obj.get("retained_count"))
        .filter(|&v| v >= 0)
        .ok_or_else(|| RpcError::value_error("Event source bounds are invalid"))?;
    let base_cursor = as_strict_int(obj.get("base_cursor"))
        .filter(|&v| v >= 0)
        .ok_or_else(|| RpcError::value_error("Event source bounds are invalid"))?;
    let next_cursor = as_strict_int(obj.get("next_cursor"))
        .filter(|&v| v >= 0)
        .ok_or_else(|| RpcError::value_error("Event source bounds are invalid"))?;
    if (retained == 0 && (base_cursor != 0 || next_cursor != 0))
        || (retained > 0 && next_cursor <= base_cursor)
    {
        return Err(RpcError::value_error("Event source bounds are invalid"));
    }
    Ok(value.clone())
}

pub fn dedupe_resolved_pairs(pairs: &[Value], excluded_resolved: &HashSet<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::new();
    for pair in pairs {
        let Some(arr) = pair.as_array() else {
            continue;
        };
        if arr.len() != 2 {
            continue;
        }
        let Some(raw) = arr[0].as_str() else {
            continue;
        };
        let Some(res) = arr[1].as_str() else {
            continue;
        };
        if raw.is_empty() || excluded_resolved.contains(res) {
            continue;
        }
        if seen.insert(res.to_string()) {
            result.push(raw.to_string());
        }
    }
    result
}

// ═══════════════════════════════════════════════════════════════════════════════
//  RPC Dispatcher
// ═══════════════════════════════════════════════════════════════════════════════

fn string_set_from(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        // event_invariants
        "delivery_and_events.check_event_log_invariants" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let allow_open_tail = payload
                .get("allow_open_tail")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Array(check_event_log_invariants_core(
                events,
                allow_open_tail,
            )))
        }

        // event_fold
        "delivery_and_events.fold_text_from_events" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (c, t) = fold_text_from_events(events);
            Ok(json!({"content": c, "thinking": t}))
        }
        "delivery_and_events.fold_cold_state_resolve" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(fold_cold_state_resolve(
                events,
                payload
                    .get("folded_c")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("folded_t")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("checkpoint_content")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("checkpoint_thinking")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                as_int_like(payload.get("checkpoint_epoch")).unwrap_or(0),
                as_int_like(payload.get("event_limit")).unwrap_or(10_000) as usize,
            ))
        }

        // conversation_delivery
        "delivery_and_events.conversation_delivery_state" => Ok(conversation_delivery_state(
            payload.get("conv_id").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("has_user_id")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            payload
                .get("no_saved_conv")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            payload
                .get("storage_free")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            payload
                .get("is_child")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            payload
                .get("has_poll")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )),
        "delivery_and_events.polled_command_delivery" => {
            let empty = Value::Object(Map::new());
            Ok(Value::String(
                polled_command_delivery(
                    payload.get("task_id").and_then(Value::as_str).unwrap_or(""),
                    payload
                        .get("completion_conv_id")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    payload
                        .get("task_delivery")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    payload.get("command").unwrap_or(&empty),
                )
                .to_string(),
            ))
        }
        "delivery_and_events.deferred_completion_refusal_parts" => {
            let empty = Value::Object(Map::new());
            Ok(deferred_completion_refusal_parts(
                payload
                    .get("no_saved_conv")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("has_conv_delivery")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("is_child")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("task_conv_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
                payload.get("fn_args").unwrap_or(&empty),
                payload.get("auto_bg_after_s").unwrap_or(&json!(60)),
            ))
        }

        // message_input_receipts
        "delivery_and_events.diagnostic_id" => Ok(Value::String(diagnostic_id(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "delivery_and_events.mailbox_log_fields" => Ok(mailbox_log_fields(
            payload.get("owner").unwrap_or(&Value::Null),
            payload.get("conversation").unwrap_or(&Value::Null),
            payload.get("run").unwrap_or(&Value::Null),
        )),
        "delivery_and_events.historical_swarm_context" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let has_binding = payload
                .get("has_binding")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Value::Array(historical_swarm_context(msgs, has_binding)))
        }
        "delivery_and_events.remember_witnesses" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(remember_witnesses(msgs)))
        }
        "delivery_and_events.partition_witnesses" => {
            let witnesses = payload
                .get("witnesses")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let consumed = string_set_from(payload.get("consumed_sigs"));
            let pend_proj: HashSet<String> = payload
                .get("pending_project")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(canonical_json).collect())
                .unwrap_or_default();
            let pend_swarm: HashSet<String> = payload
                .get("pending_swarm")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(canonical_json).collect())
                .unwrap_or_default();
            Ok(partition_witnesses(
                witnesses,
                &consumed,
                &pend_proj,
                &pend_swarm,
            ))
        }
        "delivery_and_events.scan_body_witnesses" => {
            let scan = payload
                .get("scan")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let body = payload.get("body").unwrap_or(&Value::Null);
            Ok(scan_body_witnesses(scan, body))
        }
        "delivery_and_events.extract_body_strings" => {
            let body = payload.get("body").unwrap_or(&Value::Null);
            let mut out = Vec::new();
            collect_body_strings(body, &mut out);
            Ok(Value::Array(
                out.into_iter()
                    .map(|s| Value::String(s.to_string()))
                    .collect(),
            ))
        }
        "delivery_and_events.record_consumed_sigs" => {
            let witnesses = payload
                .get("witnesses")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let prev = string_set_from(payload.get("prev_consumed"));
            let found = payload
                .get("found")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let empty = Value::Object(Map::new());
            let verified = payload.get("verified").unwrap_or(&empty);
            Ok(Value::Array(
                record_consumed_sigs(witnesses, &prev, found, verified)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }

        // event_delivery_profile_metrics
        "delivery_and_events.build_delivery_profile_metrics" => {
            let empty = Value::Object(Map::new());
            let anchors: Vec<String> = payload
                .get("anchors")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let outcomes: Vec<String> = payload
                .get("attempt_outcomes")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(build_delivery_profile_metrics(
                payload.get("profile").unwrap_or(&empty),
                &anchors,
                &outcomes,
            ))
        }

        // tool_delivery
        "delivery_and_events.arguments_digest" => Ok(Value::String(arguments_digest(
            payload.get("arguments").unwrap_or(&Value::Null),
        ))),
        "delivery_and_events.sole_call" => Ok(Value::Bool(sole_call(
            payload.get("message").unwrap_or(&Value::Null),
            payload.get("call_id").and_then(Value::as_str).unwrap_or(""),
            payload.get("name").and_then(Value::as_str).unwrap_or(""),
            payload.get("digest").and_then(Value::as_str).unwrap_or(""),
        ))),

        // project_guidance
        "delivery_and_events.rule_block_id" => Ok(Value::String(rule_block_id(
            payload.get("path").and_then(Value::as_str).unwrap_or(""),
        ))),
        "delivery_and_events.status_note" => Ok(Value::String(status_note(
            payload.get("path").and_then(Value::as_str).unwrap_or(""),
            payload.get("status").and_then(Value::as_str).unwrap_or(""),
        ))),
        "delivery_and_events.history_sources" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(
                history_sources(msgs)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "delivery_and_events.planned_guidance_texts" => {
            let empty = Map::new();
            Ok(Value::Object(planned_guidance_texts(
                payload
                    .get("rules")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
                payload
                    .get("removed")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
                payload
                    .get("present")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
                payload
                    .get("full_rendered")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
                payload
                    .get("full_digests")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
            )))
        }
        "delivery_and_events.only_managed_sections" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Bool(only_managed_sections(
                payload.get("content").unwrap_or(&Value::Null),
                rows,
            )))
        }
        "delivery_and_events.rules_differ" => {
            let empty = Map::new();
            Ok(Value::Bool(rules_differ(
                payload
                    .get("old")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
                payload
                    .get("new")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty),
            )))
        }

        // command_controls & runtime
        "delivery_and_events.merge_background_activity" => {
            let views = payload
                .get("views")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(merge_background_activity(views))
        }
        "delivery_and_events.evaluate_command_control_readiness" => {
            Ok(evaluate_command_control_readiness(
                payload
                    .get("has_service")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload.get("record").unwrap_or(&Value::Null),
                payload
                    .get("host_matches")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ))
        }

        // request_inspector_history & workspace_binding
        "delivery_and_events.is_event_page_size_error" => {
            Ok(Value::Bool(is_event_page_size_error(
                payload.get("code").and_then(Value::as_str).unwrap_or(""),
                payload.get("message").and_then(Value::as_str).unwrap_or(""),
            )))
        }
        "delivery_and_events.validate_source_guard" => {
            let expected_types = payload
                .get("expected_types")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            validate_source_guard(
                payload.get("value").unwrap_or(&Value::Null),
                payload
                    .get("expected_contract")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                expected_types,
            )
        }
        "delivery_and_events.dedupe_resolved_pairs" => {
            let pairs = payload
                .get("pairs")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let excl = string_set_from(payload.get("excluded_resolved"));
            Ok(Value::Array(
                dedupe_resolved_pairs(pairs, &excl)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }

        _ => {
            if let Some(res) = crate::deep_delivery_events::dispatch(op, payload)? {
                return Ok(res);
            }
            if let Some(res) = crate::deep_costs_lifecycle::dispatch_delivery(op, payload)? {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown delivery_and_events op: {op}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_invariants_detect_unsettled_tools_and_missing_evidence() {
        let clean = vec![
            json!({"event_id": 0, "payload": {"type": "round_start", "roundNum": 0}}),
            json!({"event_id": 1, "payload": {"type": "messages_snapshot", "kind": "request", "roundNum": 0}}),
            json!({"event_id": 2, "payload": {"type": "model_request_start", "spanId": "s1", "roundNum": 0}}),
            json!({"event_id": 3, "payload": {"type": "model_request_complete", "spanId": "s1"}}),
            json!({"event_id": 4, "payload": {"type": "tool_start", "toolCallId": "tc1", "roundNum": 0}}),
            json!({"event_id": 5, "payload": {"type": "tool_complete", "toolCallId": "tc1"}}),
            json!({"event_id": 6, "payload": {"type": "round_end", "roundNum": 0}}),
        ];
        assert!(check_event_log_invariants_core(&clean, false).is_empty());

        let broken = vec![
            json!({"event_id": 1, "payload": {"type": "round_start", "roundNum": 0}}),
            json!({"event_id": 1, "payload": {"type": "model_request_start", "spanId": "s1", "roundNum": 0}}),
        ];
        let v = check_event_log_invariants_core(&broken, false);
        let rules: Vec<&str> = v.iter().filter_map(|x| x["rule"].as_str()).collect();
        assert!(rules.contains(&"seq-regression"));
        assert!(rules.contains(&"round-pairing"));
        assert!(rules.contains(&"model-span-settlement"));
        assert!(rules.contains(&"request-evidence"));
    }

    #[test]
    fn event_fold_resets_and_mailbox_scan_work() {
        let events = vec![
            json!({"type": "delta", "content": "pre ", "thinking": "t1"}),
            json!({"type": "delta_reset"}),
            json!({"type": "delta", "content": "final"}),
        ];
        assert_eq!(
            fold_text_from_events(&events),
            ("final".to_string(), String::new())
        );

        let scan = vec![
            json!({"family": "project", "ids": ["m1"], "text": "hello world", "mailbox": "mb"}),
        ];
        let body = json!({"messages": [{"role": "user", "content": "prefix hello world suffix"}]});
        let res = scan_body_witnesses(&scan, &body);
        assert_eq!(res["matched"]["project"], json!(["m1"]));
    }

    #[test]
    fn project_guidance_block_id_and_sections_work() {
        let bid = rule_block_id("/repo/AGENTS.md");
        assert!(bid.starts_with("project_scoped_rules_03"));
        assert_eq!(bid.len(), "project_scoped_rules_".len() + 16);
        let content = Value::String(format!(
            "<!-- tofu-context:{bid}:start -->\nSource: /repo/AGENTS.md\nhi\n<!-- tofu-context:{bid}:end -->"
        ));
        assert!(only_managed_sections(&content, &[json!({"id": bid})]));
    }
}
