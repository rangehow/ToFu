//! Pure-Rust execution allowance (`execution_allowance.py`), checklist evidence (`checklist.py`),
//! and runtime injection planning / manifest ring (`injections.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::context_composer::registry::lookup_block_spec;
use crate::crypto::{py_json_dumps, sha256_hex};
use crate::rpc::RpcError;

pub const MANIFEST_LIMIT: usize = 128;
pub const MANIFEST_BYTES_LIMIT: usize = 128 * 1024;
const ONE_TRILLION: i64 = 1_000_000_000_000;

const ALLOWED_FLAGS: [&str; 6] = [
    "_isUrlPrefetch",
    "_isLifecycleCaution",
    "_isBranchContext",
    "_isPaperToolGuidance",
    "_isVuDirective",
    "_vuPromptVersion",
];

// ── Execution Allowance ────────────────────────────────────────────────────

fn fmt_number(value: i64) -> String {
    if value < ONE_TRILLION {
        value.to_string()
    } else {
        "at least 1 trillion".into()
    }
}

fn fmt_compact_number(value: Option<i64>) -> String {
    match value {
        None => "unlimited".into(),
        Some(v) if v < ONE_TRILLION => v.to_string(),
        Some(_) => ">=1e12".into(),
    }
}

fn input_forecast(
    snapshot: &Map<String, Value>,
    prompt_input_tokens: Option<i64>,
    compact: bool,
) -> String {
    let Some(pit) = prompt_input_tokens.filter(|&v| v > 0) else {
        return String::new();
    };
    let available = snapshot.get("tokens_available").and_then(Value::as_i64);
    let token_bounded = snapshot
        .get("token_bounded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fit = match available {
        None => if token_bounded {
            "unknown"
        } else {
            "unbounded"
        }
        .to_string(),
        Some(avail) => {
            let peers = avail.div_euclid(pit);
            if peers < ONE_TRILLION {
                format!("<= {peers}")
            } else {
                "upper bound >=1e12 (exact count omitted)".into()
            }
        }
    };
    if compact {
        format!(
            "Pre-note input {}; comparable-input fit {fit} (exclude output/note/growth/adaptation/others). ",
            fmt_number(pit)
        )
    } else {
        format!(
            "Pre-notice locally measured input, including messages/tools: {} tokens. Comparable-input fit: {fit}; excludes output, this notice, later context growth/provider adaptation and other work. No dispatch guarantee.\n",
            fmt_number(pit)
        )
    }
}

pub fn render_allowance(
    snapshot: &Map<String, Value>,
    round_num: i64,
    prompt_input_tokens: Option<i64>,
) -> String {
    let token_bounded = snapshot
        .get("token_bounded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let usage_known = snapshot
        .get("usage_known")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tokens_available = snapshot
        .get("tokens_available")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tokens_observed = snapshot
        .get("tokens_observed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tokens_reserved = snapshot
        .get("tokens_reserved")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tool_calls_available = snapshot.get("tool_calls_available").and_then(Value::as_i64);
    let seconds_left = snapshot.get("seconds_left").and_then(Value::as_i64);

    let tokens = if !token_bounded {
        "No finite token cap.".to_string()
    } else if !usage_known {
        "Token headroom unknown: reported consumption is incomplete.".to_string()
    } else {
        format!(
            "Unreserved token headroom: {}.",
            fmt_number(tokens_available)
        )
    };
    let tools = match tool_calls_available {
        None => "No finite tool cap.".to_string(),
        Some(v) => format!("Tool admission slots left: {}.", fmt_number(v)),
    };
    let clock = match seconds_left {
        None => "No execution deadline.".to_string(),
        Some(v) => format!(
            "Whole seconds before the effective deadline: {}.",
            fmt_number(v)
        ),
    };
    let forecast = input_forecast(snapshot, prompt_input_tokens, false);
    format!(
        "Execution allowance observed at start of model round {}; historical after that round; may change before dispatch.\n{tokens} Shared observed consumption: {} (lower bound). In-flight token reservations: {} (not actual cost). Input and output both spend the token allowance.\n{tools} Slots are never refunded. {clock}\n{forecast}Choose the next work to preserve a reviewable deliverable and evidence before exhaustion. State incomplete checks honestly; keep all original acceptance requirements and read-only/tool permissions. This observation grants no dispatch: the runtime rechecks every model request and tool call. Perform required authorized archive/review handoffs before exhaustion; a working file or self-PASS does not prove completion.",
        fmt_number(round_num),
        fmt_number(tokens_observed),
        fmt_number(tokens_reserved),
    )
}

pub fn compact_allowance(
    snapshot: &Map<String, Value>,
    round_num: i64,
    prompt_input_tokens: Option<i64>,
) -> String {
    let token_bounded = snapshot
        .get("token_bounded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let usage_known = snapshot
        .get("usage_known")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let headroom = if token_bounded && !usage_known {
        "unknown".to_string()
    } else {
        fmt_compact_number(snapshot.get("tokens_available").and_then(Value::as_i64))
    };
    let observed = fmt_compact_number(snapshot.get("tokens_observed").and_then(Value::as_i64));
    let reserved = fmt_compact_number(snapshot.get("tokens_reserved").and_then(Value::as_i64));
    let tools = fmt_compact_number(snapshot.get("tool_calls_available").and_then(Value::as_i64));
    let secs = fmt_compact_number(snapshot.get("seconds_left").and_then(Value::as_i64));
    let forecast = input_forecast(snapshot, prompt_input_tokens, true);
    format!(
        "Round {} budget snapshot; may be stale: unreserved tokens {headroom}, shared lower bound {observed}, reserved {reserved} (not spend); tool slots {tools}, whole seconds {secs}. Input/output share tokens. Preserve deliverable/evidence before exhaustion. Original checks/permissions stay. Runtime admits each call. {forecast}",
        fmt_compact_number(Some(round_num)),
    )
}

pub fn allowance_notice_decision(payload: &Value) -> Value {
    let Some(snapshot) = payload.get("snapshot").and_then(Value::as_object) else {
        return Value::Null;
    };
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prompt_input_tokens = payload.get("prompt_input_tokens").and_then(Value::as_i64);
    let empty = Map::new();
    let prior = payload
        .get("prior")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let seconds_left = snapshot.get("seconds_left").and_then(Value::as_i64);
    let initial_seconds = if prior.contains_key("initial_seconds") {
        prior.get("initial_seconds").and_then(Value::as_i64)
    } else {
        seconds_left
    };

    let mut percentages: Vec<i64> = Vec::new();
    if let Some(p) = snapshot
        .get("token_percent_remaining")
        .and_then(Value::as_i64)
    {
        percentages.push(p);
    }
    if let Some(p) = snapshot
        .get("tool_percent_available")
        .and_then(Value::as_i64)
    {
        percentages.push(p);
    }
    if let (Some(init_s), Some(cur_s)) = (initial_seconds, seconds_left) {
        let pct = if init_s != 0 {
            (cur_s * 100).div_euclid(init_s)
        } else {
            0
        };
        percentages.push(pct);
    }
    let mut level: i64 = percentages
        .into_iter()
        .map(|p| {
            if p <= 5 {
                3
            } else if p <= 20 {
                2
            } else if p <= 50 {
                1
            } else {
                0
            }
        })
        .max()
        .unwrap_or(0);

    if let (Some(pit), Some(rem)) = (
        prompt_input_tokens.filter(|&v| v > 0),
        snapshot.get("tokens_remaining").and_then(Value::as_i64),
    ) {
        let peers = rem.div_euclid(pit);
        let peer_level = if peers <= 1 {
            3
        } else if peers <= 3 {
            2
        } else if peers <= 6 {
            1
        } else {
            0
        };
        if peer_level > level {
            level = peer_level;
        }
    }
    let usage_known = snapshot
        .get("usage_known")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !usage_known {
        level = 4;
    }
    let prior_level = prior.get("level").and_then(Value::as_i64).unwrap_or(-1);
    if level <= prior_level {
        return Value::Null;
    }
    let text = render_allowance(snapshot, round_num, prompt_input_tokens);
    json!({
        "snapshot": snapshot,
        "level": level,
        "initial_seconds": initial_seconds,
        "text": text,
    })
}

// ── Checklist Evidence ─────────────────────────────────────────────────────

pub const CHECKLIST_HEADING: &str = "## Active Task Checklist";
const TODO_TOOLS: [&str; 2] = ["todo_write", "todo_list"];
const BOARD_TOOL: &str = "update_task_progress";
const GATEWAY_TOOLS: [&str; 3] = ["execute", "execute_tools", "multi_tool_use.parallel"];

pub fn checklist_snapshot_body(rendered_todo_snapshot: &str) -> String {
    format!(
        "{CHECKLIST_HEADING}\nAccepted task progress preserved by the runtime. Restoration is not an update. Status reports progress, not proof of success. Use only currently available tools for any actual update.\n{rendered_todo_snapshot}"
    )
}

pub fn checklist_accepted_result(text: &str, rendered_snapshot: &str) -> bool {
    let Some((prefix, body)) = text.split_once('\n') else {
        return false;
    };
    let accepted_prefix = prefix.starts_with("Checklist ")
        || prefix == "todo_list load: current checklist (no state change)."
        || prefix == "todo_list lookup: current checklist (no state change).";
    accepted_prefix && body == rendered_snapshot
}

pub fn checklist_board_result_visible(text: &str, rendered_snapshot: &str) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    !map.contains_key("error") && map.get("plan").and_then(Value::as_str) == Some(rendered_snapshot)
}

pub fn checklist_gateway_result_visible(text: &str, rendered_snapshot: &str) -> Option<bool> {
    let Ok(Value::Object(result)) = serde_json::from_str::<Value>(text) else {
        return None;
    };
    let rows_val = result
        .get("results")
        .filter(|v| !v.is_null() && !matches!(v, Value::Array(a) if a.is_empty()))
        .or_else(|| {
            result
                .get("program")
                .and_then(Value::as_object)
                .filter(|p| p.get("status").and_then(Value::as_str) == Some("ok"))
                .and_then(|p| p.get("childResults"))
        });
    let rows = match rows_val {
        None | Some(Value::Null) => return None,
        Some(Value::Array(arr)) => arr,
        _ => return None,
    };
    for row_v in rows.iter().rev() {
        let Some(row) = row_v.as_object() else {
            continue;
        };
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        let is_todo = TODO_TOOLS.contains(&name);
        let is_board = name == BOARD_TOOL;
        if !is_todo && !is_board {
            continue;
        }
        let done = row.get("status").and_then(Value::as_str) == Some("done");
        let truncated = row
            .get("output_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ret_err = row
            .get("retentionError")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false) && v.as_str() != Some(""));
        if done && !truncated && !ret_err {
            let output = row.get("output").and_then(Value::as_str).unwrap_or("");
            let ok = if is_todo {
                checklist_accepted_result(output, rendered_snapshot)
            } else {
                checklist_board_result_visible(output, rendered_snapshot)
            };
            if ok {
                return Some(true);
            }
        }
    }
    None
}

fn msg_text(msg: &Map<String, Value>) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.as_object()?.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_checklist_carrier(msg: &Map<String, Value>) -> bool {
    msg.get("role").and_then(Value::as_str) == Some("user")
        && msg.get("_contextComposer") == Some(&Value::Bool(true))
        && msg
            .get("_contextBlocks")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b.get("id").and_then(Value::as_str) == Some("active_checklist"))
            })
}

pub fn checklist_complete_carrier(msg: &Map<String, Value>, snapshot_body: &str) -> bool {
    let standalone = format!(
        "<!-- tofu-context:active_checklist:start -->\n<system-reminder>\n[Context authority: workflow; source: task.todo_state]\n{snapshot_body}\n</system-reminder>\n<!-- tofu-context:active_checklist:end -->"
    );
    let merged = format!(
        "<!-- tofu-context:active_checklist:start -->\n[source: task.todo_state]\n{snapshot_body}\n<!-- tofu-context:active_checklist:end -->"
    );
    let text = msg_text(msg);
    text.matches(&standalone).count() + text.matches(&merged).count() == 1
}

/// Scan messages for the latest valid checklist evidence index (returns `Option<usize>`).
pub fn checklist_evidence_index(
    messages: &[Value],
    rendered_snapshot: &str,
    snapshot_body: &str,
) -> Option<usize> {
    let mut open_calls: HashMap<String, String> = HashMap::new();
    let mut newest: Option<usize> = None;
    for (idx, msg_v) in messages.iter().enumerate() {
        let Some(msg) = msg_v.as_object() else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "assistant" {
            open_calls.clear();
            if let Some(Value::Array(calls)) = msg.get("tool_calls") {
                for call_v in calls {
                    if let Some(call) = call_v.as_object() {
                        if let Some(cid) = call.get("id").and_then(Value::as_str) {
                            if !cid.is_empty() {
                                let name = call
                                    .get("function")
                                    .and_then(Value::as_object)
                                    .and_then(|f| f.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                open_calls.insert(cid.to_string(), name.to_string());
                            }
                        }
                    }
                }
            }
        }
        if is_checklist_carrier(msg) {
            if checklist_complete_carrier(msg, snapshot_body) {
                newest = Some(idx);
            }
        } else if role == "tool" {
            let cid = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = open_calls.remove(cid).unwrap_or_default();
            let visible = if TODO_TOOLS.contains(&name.as_str()) {
                checklist_accepted_result(&msg_text(msg), rendered_snapshot)
            } else if name == BOARD_TOOL {
                checklist_board_result_visible(&msg_text(msg), rendered_snapshot)
            } else if GATEWAY_TOOLS.contains(&name.as_str()) {
                checklist_gateway_result_visible(&msg_text(msg), rendered_snapshot).unwrap_or(false)
            } else {
                false
            };
            if visible {
                newest = Some(idx);
            }
        }
    }
    newest
}

// ── Injections & Manifest Ring ─────────────────────────────────────────────

pub fn can_append_injection(messages: &[Value]) -> bool {
    let mut pending: HashSet<String> = HashSet::new();
    for msg_v in messages.iter().rev() {
        let Some(msg) = msg_v.as_object() else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "tool" => {
                let cid = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                pending.insert(cid.to_string());
            }
            "assistant" => {
                let calls = msg
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                if calls.is_empty() {
                    return true;
                }
                return calls.iter().all(|c| {
                    let cid = c.get("id").and_then(Value::as_str).unwrap_or("");
                    pending.contains(cid)
                });
            }
            "user" | "system" => return true,
            _ => {}
        }
    }
    true
}

pub fn merge_manifest_rows(
    existing_in: &[Value],
    rows: &[Value],
    replace: bool,
) -> (Vec<Value>, usize) {
    let mut existing: Vec<Value> = if replace {
        Vec::new()
    } else {
        existing_in.to_vec()
    };
    for row_v in rows {
        let Some(mut entry) = row_v.as_object().cloned() else {
            continue;
        };
        let lookup_id = entry
            .get("registryId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| entry.get("id").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        if let Some(spec) = lookup_block_spec(&lookup_id) {
            entry.insert("registryId".into(), Value::String(spec.id.into()));
            entry.insert("necessity".into(), Value::String(spec.necessity.into()));
            entry.insert("trigger".into(), Value::String(spec.trigger.into()));
            entry.insert("required".into(), Value::Bool(spec.required));
            entry.insert(
                "maxTokens".into(),
                spec.max_tokens.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            entry.insert("lane".into(), Value::String(spec.lane.into()));
        }
        let reused = entry
            .get("reused")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reason_already = entry.get("reason").and_then(Value::as_str) == Some("already_present");
        let entry_id = entry.get("id");
        let entry_hash = entry.get("hash");
        if reused
            && reason_already
            && existing
                .iter()
                .any(|old| old.get("id") == entry_id && old.get("hash") == entry_hash)
            && !existing.iter().any(|old| {
                old.get("id") == entry_id
                    && !old
                        .get("appended")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            })
        {
            continue;
        }
        if let Some(ev_id) = entry
            .get("eventId")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            if existing.iter().any(|old| old.get("eventId") == Some(ev_id)) {
                continue;
            }
        }
        let appended = entry
            .get("appended")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !appended {
            let eid = entry.get("id").cloned();
            existing.retain(|old| {
                !(old.get("id") == eid.as_ref()
                    && !old
                        .get("appended")
                        .and_then(Value::as_bool)
                        .unwrap_or(false))
            });
        }
        let entry_val = Value::Object(entry);
        if existing.last() == Some(&entry_val) {
            continue;
        }
        existing.push(entry_val);
    }

    let mut dropped = existing.len().saturating_sub(MANIFEST_LIMIT);
    if existing.len() > MANIFEST_LIMIT {
        existing.drain(0..existing.len() - MANIFEST_LIMIT);
    }
    let mut sizes: Vec<usize> = existing
        .iter()
        .map(|row| py_json_dumps(row, false, true, false).len())
        .collect();
    let mut total: usize = sizes.iter().sum();
    while !sizes.is_empty() && total > MANIFEST_BYTES_LIMIT {
        total -= sizes.remove(0);
        existing.remove(0);
        dropped += 1;
    }
    (existing, dropped)
}

struct ResolvedInjectionSpec {
    lane: String,
    source: String,
    authority: String,
    stability: String,
    lifecycle: String,
    trigger: String,
    note_kind: String,
    required: bool,
}

fn resolve_injection_spec(
    injection_id: &str,
    payload: &Value,
) -> Result<ResolvedInjectionSpec, RpcError> {
    if let Some(ov) = payload.get("spec_override").and_then(Value::as_object) {
        return Ok(ResolvedInjectionSpec {
            lane: ov.get("lane").and_then(Value::as_str).unwrap_or("").into(),
            source: ov
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            authority: ov
                .get("authority")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            stability: ov
                .get("stability")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            lifecycle: ov
                .get("lifecycle")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            trigger: ov
                .get("trigger")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            note_kind: ov
                .get("note_kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            required: ov.get("required").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    let Some(spec) = lookup_block_spec(injection_id).filter(|s| s.id == injection_id) else {
        return Err(RpcError::key(injection_id));
    };
    Ok(ResolvedInjectionSpec {
        lane: spec.lane.into(),
        source: spec.source.into(),
        authority: spec.authority.into(),
        stability: spec.stability.into(),
        lifecycle: spec.lifecycle.into(),
        trigger: spec.trigger.into(),
        note_kind: spec.note_kind.into(),
        required: spec.required,
    })
}

pub fn validate_and_plan_injection(payload: &Value) -> Result<Value, RpcError> {
    let injection_id = payload
        .get("injection_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let spec = resolve_injection_spec(injection_id, payload)?;
    if !matches!(spec.lane.as_str(), "event" | "inbox" | "bootstrap") {
        return Err(RpcError::value(format!(
            "{injection_id} cannot append a runtime message"
        )));
    }
    if let Some(flags) = payload.get("flags").and_then(Value::as_object) {
        for k in flags.keys() {
            if !ALLOWED_FLAGS.contains(&k.as_str()) {
                return Err(RpcError::value("Unsupported injection classification flag"));
            }
        }
    }
    let record_note = payload
        .get("record_note")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let display_owner = payload
        .get("display_owner")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !record_note && display_owner.is_empty() {
        return Err(RpcError::value(
            "record_note=False requires an explicit display_owner",
        ));
    }
    if !display_owner.is_empty() {
        let valid_inbox = injection_id == "inbox_delivery"
            && matches!(display_owner, "inbox-lanes" | "peer-lane");
        let valid_bootstrap = spec.lane == "bootstrap" && display_owner == "inspector";
        if !(valid_inbox || valid_bootstrap) {
            return Err(RpcError::value(
                "Unsupported display_owner for this injection",
            ));
        }
    }
    let has_task = payload
        .get("has_task")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (display_surface, eff_owner, display_reason) = if spec.lane == "bootstrap" {
        ("inspector", "inspector", "bootstrap_policy")
    } else if !display_owner.is_empty() {
        ("sidecar", display_owner, "dedicated_sidecar")
    } else if !has_task {
        ("inspector", "inspector", "no_task_projection")
    } else {
        (
            "system_note",
            "context-composer",
            if !spec.note_kind.is_empty() {
                "registered_note_kind"
            } else {
                "fallback_note_kind"
            },
        )
    };

    let disabled_blocks: HashSet<&str> = payload
        .get("disabled_blocks")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !spec.required && disabled_blocks.contains(injection_id) {
        return Ok(json!({
            "action": "skip",
            "manifest_row": {
                "id": injection_id,
                "source": spec.source,
                "authority": spec.authority,
                "injected": false,
                "appended": false,
                "placement": "tail",
                "reason": "disabled",
                "chars": 0,
                "tokens": 0,
                "appendedTokens": 0,
                "displaySurface": "none",
                "displayOwner": eff_owner,
                "displayReason": "disabled",
            }
        }));
    }

    let text_opt = payload.get("text").and_then(Value::as_str);
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    if text_opt.is_none_or(|t| t.trim().is_empty()) {
        return Ok(json!({
            "action": "skip",
            "manifest_row": {
                "id": injection_id,
                "injected": false,
                "appended": false,
                "placement": "tail",
                "reason": if reason.is_empty() { "empty" } else { reason },
                "chars": 0,
                "tokens": 0,
                "displaySurface": "none",
                "displayOwner": eff_owner,
                "displayReason": "empty",
            }
        }));
    }
    let text = text_opt.unwrap();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !can_append_injection(messages) {
        return Err(RpcError::value(
            "Context injection would split an outstanding tool batch",
        ));
    }
    if spec.lane == "bootstrap"
        && messages
            .iter()
            .any(|m| m.get("role").and_then(Value::as_str) != Some("system"))
    {
        return Err(RpcError::value(
            "Bootstrap policy must precede dialogue; runtime cannot elevate authority",
        ));
    }

    let media = payload.get("media").and_then(Value::as_array);
    let contains_human_steer = payload
        .get("contains_human_steer")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut message = Map::new();
    message.insert(
        "role".into(),
        Value::String(if spec.lane == "bootstrap" {
            "system".into()
        } else {
            "user".into()
        }),
    );
    if let Some(m) = media.filter(|a| !a.is_empty()) {
        let mut blocks = m.clone();
        blocks.push(json!({ "type": "text", "text": text }));
        message.insert("content".into(), Value::Array(blocks));
    } else {
        message.insert("content".into(), Value::String(text.to_string()));
    }
    message.insert(
        "_contextInjectionId".into(),
        Value::String(injection_id.to_string()),
    );
    if spec.lane == "inbox" {
        message.insert("_isInboxInject".into(), Value::Bool(true));
        message.insert(
            "_containsHumanSteer".into(),
            Value::Bool(contains_human_steer),
        );
    } else {
        message.insert("_isMeta".into(), Value::Bool(true));
    }
    if let Some(flags) = payload.get("flags").and_then(Value::as_object) {
        for (k, v) in flags {
            message.insert(k.clone(), v.clone());
        }
    }

    let digest = sha256_hex(text.as_bytes())[..16].to_string();
    let reason_full = if reason.is_empty() {
        spec.trigger.as_str()
    } else {
        reason
    };
    let reason_trunc: String = reason_full.chars().take(240).collect();
    let tokens = payload.get("tokens").and_then(Value::as_i64).unwrap_or(0);
    let round_num = payload.get("round_num").cloned().unwrap_or(Value::Null);
    let event_id = payload
        .get("event_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut row = Map::new();
    row.insert("id".into(), Value::String(injection_id.to_string()));
    row.insert("source".into(), Value::String(spec.source.clone()));
    row.insert("authority".into(), Value::String(spec.authority.clone()));
    row.insert(
        "placement".into(),
        Value::String(if spec.lane == "bootstrap" {
            "system".into()
        } else {
            "tail".into()
        }),
    );
    row.insert("stability".into(), Value::String(spec.stability.clone()));
    row.insert("lifecycle".into(), Value::String(spec.lifecycle.clone()));
    row.insert("injected".into(), Value::Bool(true));
    row.insert("appended".into(), Value::Bool(true));
    row.insert(
        "delivery".into(),
        Value::String("appended_not_acknowledged".into()),
    );
    row.insert("chars".into(), json!(text.chars().count()));
    row.insert("tokens".into(), json!(tokens));
    row.insert("hash".into(), Value::String(digest));
    row.insert("reason".into(), Value::String(reason_trunc));
    row.insert("round".into(), round_num);
    row.insert(
        "displaySurface".into(),
        Value::String(display_surface.into()),
    );
    row.insert("displayOwner".into(), Value::String(eff_owner.into()));
    row.insert("displayReason".into(), Value::String(display_reason.into()));
    row.insert("eventId".into(), Value::String(event_id.to_string()));
    row.insert("appendedTokens".into(), json!(tokens));
    if let Some(m) = media.filter(|a| !a.is_empty()) {
        let img_count = m
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("image_url"))
            .count();
        row.insert("images".into(), json!(img_count));
    }

    Ok(json!({
        "action": "append",
        "message": Value::Object(message),
        "manifest_row": Value::Object(row),
        "display_surface": display_surface,
        "note_kind": if !spec.note_kind.is_empty() { spec.note_kind } else { "context-injection".to_string() },
    }))
}

pub fn filter_diagnostic_row(payload: &Value) -> Result<Value, RpcError> {
    let injection_id = payload
        .get("injection_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(spec) = lookup_block_spec(injection_id).filter(|s| s.id == injection_id) else {
        return Err(RpcError::key(injection_id));
    };
    if spec.lane != "telemetry" {
        return Err(RpcError::value(
            "Diagnostic requires a telemetry-only registry entry",
        ));
    }
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let mut safe = Map::new();
    if let Some(metrics) = payload.get("metrics").and_then(Value::as_object) {
        for (k, v) in metrics.iter().take(24) {
            if k.chars().count() > 64 {
                continue;
            }
            let ok = match v {
                Value::Bool(_) => true,
                Value::Number(n) => n.as_i64().is_some() || n.as_f64().is_some_and(f64::is_finite),
                _ => false,
            };
            if ok {
                safe.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(json!({
        "id": injection_id,
        "source": spec.source,
        "placement": "telemetry",
        "injected": false,
        "appended": false,
        "chars": 0,
        "tokens": 0,
        "reason": reason,
        "metrics": safe,
    }))
}

pub fn dispatch_allowance_checklist_injections(
    op: &str,
    payload: &Value,
) -> Result<Value, RpcError> {
    let empty = Map::new();
    match op {
        "context.render_allowance" => {
            let snap = payload
                .get("snapshot")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let pit = payload.get("prompt_input_tokens").and_then(Value::as_i64);
            Ok(Value::String(render_allowance(snap, round_num, pit)))
        }
        "context.compact_allowance" => {
            let snap = payload
                .get("snapshot")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let round_num = payload
                .get("round_num")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let pit = payload.get("prompt_input_tokens").and_then(Value::as_i64);
            Ok(Value::String(compact_allowance(snap, round_num, pit)))
        }
        "context.allowance_notice_decision" => Ok(allowance_notice_decision(payload)),
        "context.checklist_snapshot_body" => {
            let snap = payload
                .get("rendered_snapshot")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(checklist_snapshot_body(snap)))
        }
        "context.checklist_accepted_result" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let snap = payload
                .get("rendered_snapshot")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Bool(checklist_accepted_result(text, snap)))
        }
        "context.checklist_board_result_visible" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let snap = payload
                .get("rendered_snapshot")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Bool(checklist_board_result_visible(text, snap)))
        }
        "context.checklist_gateway_result_visible" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let snap = payload
                .get("rendered_snapshot")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(match checklist_gateway_result_visible(text, snap) {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            })
        }
        "context.checklist_complete_carrier" => {
            let msg = payload
                .get("message")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let body = payload
                .get("snapshot_body")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::Bool(checklist_complete_carrier(msg, body)))
        }
        "context.checklist_evidence_index" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let snap = payload
                .get("rendered_snapshot")
                .and_then(Value::as_str)
                .unwrap_or("");
            let body = payload
                .get("snapshot_body")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(match checklist_evidence_index(msgs, snap, body) {
                Some(i) => json!(i),
                None => Value::Null,
            })
        }
        "context.can_append_injection" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Bool(can_append_injection(msgs)))
        }
        "context.merge_manifest_rows" => {
            let existing = payload
                .get("existing")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let replace = payload
                .get("replace")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (merged, dropped) = merge_manifest_rows(existing, rows, replace);
            Ok(json!({ "manifest": merged, "dropped": dropped }))
        }
        "context.plan_append_injection" => validate_and_plan_injection(payload),
        "context.filter_diagnostic_row" => filter_diagnostic_row(payload),
        _ => Err(RpcError::value(format!(
            "unknown allowance/checklist/inj op: {op}"
        ))),
    }
}
