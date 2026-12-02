use crate::error::RpcResult;
use chrono::{Datelike, Local, TimeZone};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

fn format_reset_clock_local(until: f64, now: f64) -> String {
    if !until.is_finite() || !now.is_finite() {
        return String::new();
    }
    let until_secs = until.trunc() as i64;
    let now_secs = now.trunc() as i64;
    let (Some(u_dt), Some(n_dt)) = (
        Local.timestamp_opt(until_secs, 0).single(),
        Local.timestamp_opt(now_secs, 0).single(),
    ) else {
        return String::new();
    };
    if (u_dt.year(), u_dt.month(), u_dt.day()) != (n_dt.year(), n_dt.month(), n_dt.day()) {
        u_dt.format("%m-%d %H:%M").to_string()
    } else {
        u_dt.format("%H:%M").to_string()
    }
}

const TERMINAL_STATUSES: &[&str] = &["done", "error", "aborted", "interrupted"];
const POST_SETTLEMENT_OBSERVER_EVENTS: &[&str] = &[
    "round_committed",
    "preference_learned",
    "swarm_phase",
    "swarm_agent_phase",
    "swarm_agent_progress",
    "swarm_agent_complete",
    "swarm_agent_tool_call",
    "swarm_message_receipt",
];
const TERMINAL_EVENT_TYPES: &[&str] = &["done", "error", "aborted"];

const GATEWAY_RETRY_TOKEN: &str = "Upstream error";
const RETRY_REASON_CLASSES: &[&str] = &[
    "Waiting for network recovery",
    "Network recovered",
    GATEWAY_RETRY_TOKEN,
    "Endpoint unreachable",
    "Request timed out",
    "Waiting for model (rate-limited)",
    "Waiting for model (retry backoff)",
    "Waiting for model (shared project limit)",
    "Key balance exhausted",
    "Subscription quota reached",
    "Rate limited (429)",
];

const REAPER_WAIT_MARGIN_S: f64 = 300.0;
const REAPER_WAIT_FLOOR_S: f64 = 60.0;
const MAX_RECORDED_CONVERSATIONS: usize = 100;

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn bounded_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn bounded_val_str(v: Option<&Value>, max_chars: usize) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => bounded_str(s, max_chars),
        Some(other) => bounded_str(&value_to_py_str(other), max_chars),
    }
}

fn format_commas_usize(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

fn nudge_int(v: Option<&Value>) -> i64 {
    let parsed = match v {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    parsed.clamp(0, 1_000_000)
}

pub fn public_tool_nudge_evidence(value: &Value) -> Vec<Value> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let start = arr.len().saturating_sub(8);
    for nudge in arr[start..].iter().rev() {
        let Some(map) = nudge.as_object() else {
            continue;
        };
        let tools: Vec<Value> = map
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .take(6)
                    .map(|item| Value::String(bounded_val_str(Some(item), 128)))
                    .collect()
            })
            .unwrap_or_default();
        return vec![json!({
            "afterRound": nudge_int(map.get("afterRound")),
            "targetRound": nudge_int(map.get("targetRound")),
            "reason": bounded_val_str(map.get("reason"), 64),
            "chainLength": nudge_int(map.get("chainLength")),
            "tools": tools,
            "max": nudge_int(map.get("max")),
        })];
    }
    Vec::new()
}

#[allow(clippy::too_many_arguments)]
pub fn terminal_state_log_summary(
    finish_reason: Option<&str>,
    model: Option<&str>,
    provider_id: Option<&str>,
    content_len: usize,
    thinking_len: usize,
    usage: Option<&Value>,
    api_rounds_count: usize,
    cost: Option<&Value>,
    persisted: bool,
) -> String {
    let fr = finish_reason.filter(|s| !s.is_empty()).unwrap_or("none");
    let mdl = model.filter(|s| !s.is_empty()).unwrap_or("?");
    let prov = provider_id.filter(|s| !s.is_empty()).unwrap_or("?");
    let usage_obj = usage.and_then(Value::as_object);
    let usage_truthy = usage_obj.is_some_and(|m| !m.is_empty());
    let u_in = usage_obj
        .and_then(|u| u.get("inputTokens").or_else(|| u.get("input_tokens")))
        .map(value_to_py_str)
        .unwrap_or_else(|| "?".to_string());
    let u_out = usage_obj
        .and_then(|u| u.get("outputTokens").or_else(|| u.get("output_tokens")))
        .map(value_to_py_str)
        .unwrap_or_else(|| "?".to_string());
    let cost_cny = cost
        .and_then(Value::as_object)
        .and_then(|c| c.get("costCny"))
        .map(value_to_py_str)
        .unwrap_or_else(|| "none".to_string());
    let usage_bool = if usage_truthy { "True" } else { "False" };
    let pers_bool = if persisted { "True" } else { "False" };
    format!(
        "finishReason={fr} model={mdl} provider={prov} content={content_len}chars thinking={thinking_len}chars usage={usage_bool}(in={u_in},out={u_out}) apiRounds={api_rounds_count} cost={cost_cny} persisted={pers_bool}"
    )
}

pub fn is_post_tool_state_evidence(event: &Value) -> bool {
    event.as_object().is_some_and(|m| {
        m.get("type").and_then(Value::as_str) == Some("messages_snapshot")
            && m.get("kind").and_then(Value::as_str) == Some("state")
    })
}

pub fn is_post_settlement_observer_event(
    task_status: Option<&str>,
    event_type: Option<&str>,
) -> bool {
    task_status.is_some_and(|s| TERMINAL_STATUSES.contains(&s))
        && event_type.is_some_and(|t| POST_SETTLEMENT_OBSERVER_EVENTS.contains(&t))
}

pub fn assign_message_ids(messages: &[Value]) -> Value {
    let mut out = messages.to_vec();
    let mut changed = false;
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut duplicate_warnings: Vec<Value> = Vec::new();
    for i in 0..out.len() {
        let is_obj = out[i].is_object();
        if !is_obj {
            continue;
        }
        let needs_id = out[i]
            .as_object()
            .and_then(|m| m.get("_msgId"))
            .is_none_or(|v| !value_is_truthy(v));
        if needs_id {
            let new_id = Uuid::new_v4().to_string();
            out[i]
                .as_object_mut()
                .unwrap()
                .insert("_msgId".to_string(), Value::String(new_id));
            changed = true;
        }
        let mid = value_to_py_str(out[i].as_object().unwrap().get("_msgId").unwrap());
        if let Some(&prev) = seen.get(&mid) {
            duplicate_warnings.push(json!({
                "mid": mid.chars().take(16).collect::<String>(),
                "prev": prev,
                "idx": i,
            }));
            let replacement = Uuid::new_v4().to_string();
            if let Some(prev_obj) = out[prev].as_object_mut() {
                prev_obj.insert("_msgId".to_string(), Value::String(replacement.clone()));
            }
            seen.insert(replacement, prev);
            changed = true;
        }
        seen.insert(mid, i);
    }
    json!({
        "changed": changed,
        "messages": out,
        "duplicates": duplicate_warnings,
    })
}

pub fn find_message_by_id(messages: &[Value], msg_id: &str) -> Option<usize> {
    if msg_id.is_empty() {
        return None;
    }
    for (i, m) in messages.iter().enumerate() {
        if m.as_object()
            .and_then(|o| o.get("_msgId"))
            .and_then(Value::as_str)
            == Some(msg_id)
        {
            return Some(i);
        }
    }
    None
}

pub fn strip_base64_for_snapshot(messages: &[Value]) -> Vec<Value> {
    let mut stripped = Vec::with_capacity(messages.len());
    for msg in messages {
        let Some(orig) = msg.as_object() else {
            stripped.push(msg.clone());
            continue;
        };
        let mut m = orig.clone();
        m.remove("_responses_items");
        m.remove("_anthropic_content_blocks");
        m.remove("_tofuSameRoleSeam");

        if let Some(content) = m.get("content").cloned() {
            match content {
                Value::Array(blocks) => {
                    let mut new_blocks = Vec::with_capacity(blocks.len());
                    for block in blocks {
                        if let Some(b_obj) = block.as_object() {
                            if b_obj.get("type").and_then(Value::as_str) == Some("image_url") {
                                let url = b_obj
                                    .get("image_url")
                                    .and_then(Value::as_object)
                                    .and_then(|iu| iu.get("url"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let size = url.chars().count();
                                new_blocks.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("[base64 image, {} chars]", format_commas_usize(size))
                                    }
                                }));
                                continue;
                            }
                        }
                        new_blocks.push(block);
                    }
                    m.insert("content".to_string(), Value::Array(new_blocks));
                }
                Value::String(s) => {
                    let total = s.chars().count();
                    if total > 100_000 {
                        let head: String = s.chars().take(1000).collect();
                        m.insert(
                            "content".to_string(),
                            Value::String(format!(
                                "{head}\n... [{} chars total]",
                                format_commas_usize(total)
                            )),
                        );
                    }
                }
                _ => {}
            }
        }

        if let Some(Value::Array(tcs)) = m.get("tool_calls").cloned() {
            let mut new_tcs = Vec::with_capacity(tcs.len());
            for tc in tcs {
                if let Some(tc_obj) = tc.as_object() {
                    let mut tc2 = tc_obj.clone();
                    if let Some(fn_obj) = tc2.get("function").and_then(Value::as_object).cloned() {
                        let truncated_args = fn_obj
                            .get("arguments")
                            .and_then(Value::as_str)
                            .and_then(|args_str| {
                                let total = args_str.chars().count();
                                if total > 50_000 {
                                    let head: String = args_str.chars().take(2000).collect();
                                    Some(format!(
                                        "{head}\n... [{} chars total]",
                                        format_commas_usize(total)
                                    ))
                                } else {
                                    None
                                }
                            });
                        if let Some(replacement) = truncated_args {
                            let mut fn2 = fn_obj;
                            fn2.insert("arguments".to_string(), Value::String(replacement));
                            tc2.insert("function".to_string(), Value::Object(fn2));
                        }
                    }
                    new_tcs.push(Value::Object(tc2));
                } else {
                    new_tcs.push(tc);
                }
            }
            m.insert("tool_calls".to_string(), Value::Array(new_tcs));
        }

        stripped.push(Value::Object(m));
    }
    stripped
}

pub fn advance_phase_snapshot(
    current_phase: Option<&Value>,
    interrupted_by_compaction: Option<&Value>,
    event: &Value,
    observed_at: i64,
) -> Value {
    let Some(ev) = event.as_object() else {
        return json!({
            "changed": false,
            "installsPhaseSnapshot": false,
        });
    };
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if ev_type == "phase" {
        let mut p = Map::new();
        p.insert(
            "phase".to_string(),
            ev.get("phase").cloned().unwrap_or(Value::Null),
        );
        p.insert(
            "detail".to_string(),
            ev.get("detail")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        p.insert("emittedAt".to_string(), Value::from(observed_at));
        for key in [
            "detailKey",
            "detailArgs",
            "model",
            "toolContext",
            "toolContextTools",
            "tools",
            "toolCallId",
        ] {
            if let Some(v) = ev.get(key) {
                if value_is_truthy(v) {
                    p.insert(key.to_string(), v.clone());
                }
            }
        }
        if let Some(Value::Object(route)) = ev.get("modelRoute") {
            p.insert("modelRoute".to_string(), Value::Object(route.clone()));
        }
        if let Some(rn) = ev.get("roundNum") {
            if value_is_truthy(rn) {
                p.insert("round".to_string(), rn.clone());
            }
        }
        let is_compacting = p.get("phase").and_then(Value::as_str) == Some("compacting");
        let (set_interrupted, pop_interrupted, new_interrupted) = if is_compacting {
            let already_compacting = current_phase
                .and_then(Value::as_object)
                .and_then(|cp| cp.get("phase"))
                .and_then(Value::as_str)
                == Some("compacting");
            if !already_compacting {
                (true, false, current_phase.cloned().unwrap_or(Value::Null))
            } else {
                (false, false, Value::Null)
            }
        } else {
            (false, true, Value::Null)
        };
        return json!({
            "changed": true,
            "installsPhaseSnapshot": true,
            "newPhase": Value::Object(p),
            "setInterrupted": set_interrupted,
            "newInterrupted": new_interrupted,
            "popInterrupted": pop_interrupted,
        });
    }
    if ev_type == "delta" || TERMINAL_EVENT_TYPES.contains(&ev_type) {
        return json!({
            "changed": true,
            "installsPhaseSnapshot": false,
            "newPhase": Value::Null,
            "setInterrupted": false,
            "newInterrupted": Value::Null,
            "popInterrupted": true,
        });
    }
    if ev_type == "compaction_done"
        && current_phase
            .and_then(Value::as_object)
            .and_then(|cp| cp.get("phase"))
            .and_then(Value::as_str)
            == Some("compacting")
    {
        if let Some(Value::Object(inter)) = interrupted_by_compaction {
            let mut resumed = Map::new();
            for (k, v) in inter {
                if k != "seq" {
                    resumed.insert(k.clone(), v.clone());
                }
            }
            resumed.insert("emittedAt".to_string(), Value::from(observed_at));
            return json!({
                "changed": true,
                "installsPhaseSnapshot": true,
                "newPhase": Value::Object(resumed),
                "setInterrupted": false,
                "newInterrupted": Value::Null,
                "popInterrupted": true,
            });
        }
        return json!({
            "changed": true,
            "installsPhaseSnapshot": false,
            "newPhase": Value::Null,
            "setInterrupted": false,
            "newInterrupted": Value::Null,
            "popInterrupted": true,
        });
    }
    if ev_type == "tool_start" {
        if let Some(cp) = current_phase.and_then(Value::as_object) {
            let cp_tc = cp.get("toolCallId");
            if cp_tc.is_some_and(value_is_truthy) && cp_tc == ev.get("toolCallId") {
                return json!({
                    "changed": true,
                    "installsPhaseSnapshot": false,
                    "newPhase": Value::Null,
                    "setInterrupted": false,
                    "newInterrupted": Value::Null,
                    "popInterrupted": false,
                });
            }
        }
    }
    json!({
        "changed": false,
        "installsPhaseSnapshot": false,
    })
}

pub fn opaque_reasoning_replay_tokens(
    assistant_message: &Value,
    thinking_tokens: Option<&Value>,
) -> i64 {
    let Some(msg) = assistant_message.as_object() else {
        return 0;
    };
    let has_responses_opaque = msg
        .get("_responses_items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.as_object().is_some_and(|o| {
                    o.get("type").and_then(Value::as_str) == Some("reasoning")
                        && o.get("encrypted_content").is_some_and(value_is_truthy)
                })
            })
        });
    let has_anthropic_opaque = msg
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|block| {
                block.as_object().is_some_and(|o| {
                    o.get("type").and_then(Value::as_str) == Some("redacted_thinking")
                        && o.get("data").is_some_and(value_is_truthy)
                })
            })
        });
    if !has_responses_opaque && !has_anthropic_opaque {
        return 0;
    }
    match thinking_tokens {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    }
}

pub fn compute_total_prompt_tokens(
    prompt_tokens: i64,
    cache_write: i64,
    cache_read: i64,
    effective_prompt_tokens: Option<&Value>,
) -> i64 {
    let eff = match effective_prompt_tokens {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    };
    if eff > 0 {
        eff
    } else if (cache_write != 0 || cache_read != 0) && prompt_tokens <= cache_write + cache_read {
        prompt_tokens + cache_write + cache_read
    } else {
        prompt_tokens
    }
}

pub fn dispatch_retry_phase_spec(
    model: &str,
    attempt: i64,
    reason: &str,
    status_code: i64,
    strict_model: bool,
) -> Value {
    let reason_class = if RETRY_REASON_CLASSES.contains(&reason) {
        reason
    } else if !reason.is_empty() {
        "other"
    } else {
        ""
    };
    let legacy = if status_code == 429 {
        format!("⏳ 模型 {model} 限流中，正在排队重试 (第 {attempt} 次)…")
    } else if reason == GATEWAY_RETRY_TOKEN {
        if strict_model {
            format!("⚠️ 后端网关暂时不可用，正在等待恢复（模型保持 {model}，不会自动切换）… 第 {attempt} 次")
        } else {
            format!("⚠️ 池救援候选 {model} 的上游暂时不可用，正在尝试其它可用路由… 第 {attempt} 次")
        }
    } else if !reason.is_empty() {
        format!("Retrying… {reason} ({model}, attempt {attempt})")
    } else {
        format!("Retrying {model}… (attempt {attempt})")
    };
    let mode = if reason == "Waiting for network recovery" {
        "wait"
    } else if reason == "Network recovered" {
        "complete_wait"
    } else {
        "emit"
    };
    json!({
        "reasonClass": reason_class,
        "budgetMode": mode,
        "legacyDetail": legacy,
        "dispatchMode": if strict_model { "strict_model" } else { "pool_rescue" },
    })
}

#[allow(clippy::too_many_arguments)]
pub fn model_request_complete_fields(
    status: &str,
    finish_reason: &str,
    usage_value: Option<&Value>,
    span_id: &str,
    model: &str,
    task_provider_id: &str,
    duration_ms: i64,
    tag: &str,
    round_num: Option<i64>,
    has_error: bool,
    error_type_name: &str,
    error_kind: Option<&str>,
    envelope_kind_override: Option<&str>,
    error_detail_text: &str,
    error_url: &str,
    error_status_code: i64,
    error_failure_stage: &str,
    error_network_route: Option<&Value>,
) -> Value {
    let usage_obj = usage_value.and_then(Value::as_object);
    let dispatch_meta = usage_obj
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);
    let network_route = usage_obj
        .and_then(|u| u.get("_network_route"))
        .and_then(Value::as_object)
        .or_else(|| error_network_route.and_then(Value::as_object));
    let failure_stage_raw = usage_obj
        .and_then(|u| u.get("_failure_stage"))
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| error_failure_stage.to_string());
    let failure_stage = bounded_str(&failure_stage_raw, 80);

    let resolved_model = dispatch_meta
        .and_then(|d| d.get("model"))
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| {
            if !model.is_empty() {
                model.to_string()
            } else {
                "?".to_string()
            }
        });
    let resolved_provider = dispatch_meta
        .and_then(|d| d.get("provider_id"))
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| task_provider_id.to_string());

    let mut fields = Map::new();
    fields.insert("spanId".to_string(), Value::String(span_id.to_string()));
    fields.insert(
        "model".to_string(),
        Value::String(bounded_str(&resolved_model, 160)),
    );
    fields.insert(
        "providerId".to_string(),
        Value::String(bounded_str(&resolved_provider, 160)),
    );
    fields.insert("status".to_string(), Value::String(status.to_string()));
    fields.insert(
        "finishReason".to_string(),
        Value::String(bounded_str(finish_reason, 80)),
    );
    fields.insert("durationMs".to_string(), Value::from(duration_ms.max(0)));
    fields.insert(
        "requestLevel".to_string(),
        Value::String("logical".to_string()),
    );
    fields.insert(
        "requestTag".to_string(),
        Value::String(bounded_str(tag, 80)),
    );

    if let Some(kh) = dispatch_meta
        .and_then(|d| d.get("key_hint"))
        .filter(|v| value_is_truthy(v))
    {
        let kh_s = bounded_str(&value_to_py_str(kh), 64);
        if !kh_s.is_empty() {
            fields.insert("keyHint".to_string(), Value::String(kh_s));
        }
    }
    if let Some(ss) = usage_obj
        .and_then(|u| u.get("_stream_state"))
        .filter(|v| value_is_truthy(v))
    {
        let ss_s = bounded_str(&value_to_py_str(ss), 80);
        if !ss_s.is_empty() {
            fields.insert("streamState".to_string(), Value::String(ss_s));
        }
    }
    if let Some(rn) = round_num {
        fields.insert("roundNum".to_string(), Value::from(rn));
    }
    if let Some(nr) = network_route {
        for (ev_key, route_key, limit) in [
            ("routeId", "routeId", 160usize),
            ("routeMode", "routeMode", 24usize),
            ("routeDecision", "decisionReason", 80usize),
        ] {
            if let Some(rv) = nr.get(route_key).filter(|v| value_is_truthy(v)) {
                let s = bounded_str(&value_to_py_str(rv), limit);
                if !s.is_empty() {
                    fields.insert(ev_key.to_string(), Value::String(s));
                }
            }
        }
    }
    if !failure_stage.is_empty() {
        fields.insert("failureStage".to_string(), Value::String(failure_stage));
    }

    if has_error {
        let ek = error_kind
            .filter(|s| !s.is_empty())
            .unwrap_or(error_type_name);
        fields.insert("errorKind".to_string(), Value::String(bounded_str(ek, 160)));
        if status == "failed" {
            let env_k = error_kind
                .filter(|s| !s.is_empty())
                .or(envelope_kind_override)
                .unwrap_or("generic");
            fields.insert("envelopeKind".to_string(), Value::String(env_k.to_string()));
        }
        let collapsed: String = error_detail_text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        fields.insert(
            "errorDetail".to_string(),
            Value::String(bounded_str(&collapsed, 400)),
        );
        if !error_url.is_empty() {
            fields.insert(
                "errorUrl".to_string(),
                Value::String(bounded_str(error_url, 400)),
            );
        }
        if error_status_code > 0 {
            fields.insert("statusCode".to_string(), Value::from(error_status_code));
        }
    } else if status == "failed" {
        let semantic_progress_timeout = usage_obj.is_some_and(|u| {
            u.get("_semantic_progress_timeout")
                .is_some_and(value_is_truthy)
                || u.get("_no_actionable_timeout").is_some_and(value_is_truthy)
        });
        let malformed_stream =
            usage_obj.is_some_and(|u| u.get("_malformed_stream").is_some_and(value_is_truthy));
        let semantic_stall_s: f64 = if let Some(u) = usage_obj {
            if let Some(idle_ms) = u.get("_semantic_progress_idle_ms").and_then(val_as_f64) {
                (idle_ms / 1000.0).max(0.0)
            } else if let Some(v) = u
                .get("_no_actionable_stall_elapsed_s")
                .filter(|v| value_is_truthy(v))
                .and_then(val_as_f64)
            {
                v.max(0.0)
            } else if let Some(v) = u
                .get("_no_actionable_timeout_s")
                .filter(|v| value_is_truthy(v))
                .and_then(val_as_f64)
            {
                v.max(0.0)
            } else if let Some(v) = u.get("stream_elapsed_ms").and_then(val_as_f64) {
                (v / 1000.0).max(0.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let (ek, env_k, detail) = if semantic_progress_timeout {
            (
                "SemanticProgressTimeout",
                "abnormal_stop",
                format!(
                    "No new reasoning progress, assistant text, or tool action for {semantic_stall_s:.1}s; the rolling semantic-stall window expired."
                ),
            )
        } else if malformed_stream {
            (
                "MalformedProviderStream",
                "premature_close",
                "At least one provider stream frame was malformed and discarded.".to_string(),
            )
        } else {
            (
                "PrematureStreamClose",
                "premature_close",
                "The upstream stream ended without a complete terminal frame.".to_string(),
            )
        };
        fields.insert("errorKind".to_string(), Value::String(ek.to_string()));
        fields.insert("envelopeKind".to_string(), Value::String(env_k.to_string()));
        fields.insert("errorDetail".to_string(), Value::String(detail));
    }

    Value::Object(fields)
}

fn val_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

pub fn tool_wire_projection_fields(
    diagnostic: &Value,
    model: &str,
    parent_span_id: &str,
    dispatch_seq: i64,
    turn: &Value,
    round_num: Option<i64>,
) -> Value {
    let diag = diagnostic.as_object();
    let names = |key: &str| -> Value {
        let items: Vec<Value> = diag
            .and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .take(128)
                    .map(|n| Value::String(bounded_val_str(Some(n), 160)))
                    .collect()
            })
            .unwrap_or_default();
        Value::Array(items)
    };
    let count = |key: &str| -> i64 {
        diag.and_then(|d| d.get(key))
            .and_then(|v| match v {
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                Value::Bool(b) => Some(i64::from(*b)),
                _ => None,
            })
            .unwrap_or(0)
            .max(0)
    };
    let diag_model = diag
        .and_then(|d| d.get("model"))
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| {
            if !model.is_empty() {
                model.to_string()
            } else {
                "?".to_string()
            }
        });
    let mut fields = Map::new();
    fields.insert(
        "model".to_string(),
        Value::String(bounded_str(&diag_model, 160)),
    );
    fields.insert(
        "backend".to_string(),
        Value::String(bounded_val_str(diag.and_then(|d| d.get("backend")), 80)),
    );
    fields.insert("toolNames".to_string(), names("toolNames"));
    fields.insert("toolCount".to_string(), Value::from(count("toolCount")));
    fields.insert(
        "schemaTokens".to_string(),
        Value::from(count("schemaTokens")),
    );
    fields.insert(
        "schemaFingerprint".to_string(),
        Value::String(bounded_val_str(
            diag.and_then(|d| d.get("schemaFingerprint")),
            64,
        )),
    );
    if let Some(cl) = diag
        .and_then(|d| d.get("contextLineage"))
        .filter(|v| v.is_object())
    {
        fields.insert("contextLineage".to_string(), cl.clone());
    }
    fields.insert(
        "schemaBudgetTokens".to_string(),
        Value::from(count("schemaBudgetTokens")),
    );
    fields.insert(
        "budgetDroppedNames".to_string(),
        names("budgetDroppedNames"),
    );
    fields.insert("compactedNames".to_string(), names("compactedNames"));
    fields.insert(
        "toolNameBytes".to_string(),
        Value::from(count("toolNameBytes")),
    );
    fields.insert(
        "toolNameBudgetBytes".to_string(),
        Value::from(count("toolNameBudgetBytes")),
    );
    fields.insert(
        "executableToolCount".to_string(),
        Value::from(count("executableToolCount")),
    );
    fields.insert(
        "parentSpanId".to_string(),
        Value::String(parent_span_id.to_string()),
    );
    fields.insert("dispatchSeq".to_string(), Value::from(dispatch_seq));
    fields.insert("turn".to_string(), turn.clone());
    if let Some(rn) = round_num {
        fields.insert("roundNum".to_string(), Value::from(rn));
    }
    Value::Object(fields)
}

#[allow(clippy::too_many_arguments)]
pub fn waiting_phase_fields(
    status_kind: &str,
    tool_name: &str,
    tool_call_elapsed_s: i64,
    cooldown_cause: &str,
    cooldown_until: f64,
    requires_user_action: bool,
    reset_clock: &str,
    now_epoch: f64,
    label: &str,
    secs: i64,
    idle_secs: i64,
) -> Value {
    if status_kind == "preparing_tool_call" {
        if !tool_name.is_empty() {
            let elapsed = tool_call_elapsed_s.max(0);
            return json!({
                "phase": "llm_thinking",
                "detailKey": "stream.phase.preparingToolCall",
                "detail": format!("{label} is preparing a {tool_name} call ({elapsed}s)…"),
                "detailArgs": {"model": label, "tool": tool_name, "elapsed": elapsed},
            });
        }
        return json!({
            "phase": "llm_thinking",
            "detailKey": "stream.phase.generatingResponse",
            "detail": format!("{label} is preparing a tool call ({secs}s total)…"),
            "detailArgs": {},
        });
    }
    if status_kind == "stream_stalled" {
        return json!({
            "phase": "stream_stalled",
            "detailKey": "stream.phase.streamStalled",
            "detail": format!("No new model progress for {idle_secs}s ({secs}s total) — {label} is still connected…"),
            "detailArgs": {"model": label, "elapsed": secs, "idle": idle_secs},
        });
    }
    if cooldown_cause == "quota" || (!cooldown_cause.is_empty() && cooldown_until > now_epoch) {
        if cooldown_until > now_epoch {
            let effective_clock = if reset_clock.is_empty() {
                format_reset_clock_local(cooldown_until, now_epoch)
            } else {
                reset_clock.to_string()
            };
            let detail = if requires_user_action {
                format!(
                    "{label} reached its upstream usage limit — waiting for the quota window to reset at {effective_clock} ({secs}s so far). To resume sooner, recharge or upgrade; the task keeps waiting either way and continues at the reset."
                )
            } else {
                format!(
                    "{label} reached its upstream usage limit — waiting for the quota window to reset at {effective_clock} ({secs}s so far). The task continues automatically; no action is needed."
                )
            };
            return json!({
                "phase": "waiting_model",
                "detailKey": if requires_user_action {
                    "stream.phase.waitingQuotaResetAction"
                } else {
                    "stream.phase.waitingQuotaReset"
                },
                "detail": detail,
                "detailArgs": {"model": label, "elapsed": secs, "until": effective_clock},
            });
        }
        let recovery_model = if label.is_empty() {
            "model".to_string()
        } else {
            bounded_str(label, 200)
        };
        return json!({
            "useWaitPhaseFields": true,
            "phase": "waiting_model",
            "detailKey": "stream.phase.waitingQuotaRecovery",
            "detail": format!(
                "{recovery_model} reached an upstream limit. The provider did not report a reset time; waiting and retrying automatically."
            ),
            "detailArgs": {"model": recovery_model},
        });
    }
    if status_kind == "waiting_headers" {
        return json!({
            "phase": "waiting_model",
            "detailKey": "stream.phase.waitingForProviderResponse",
            "detail": format!("Request sent {secs}s ago; the {label} model service has not responded yet…"),
            "detailArgs": {"model": label, "elapsed": secs},
        });
    }
    json!({
        "phase": "waiting_model",
        "detailKey": "stream.phase.waitingForResponse",
        "detail": format!("Waiting {secs}s for {label} to respond…"),
        "detailArgs": {"model": label, "elapsed": secs},
    })
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_terminal_stamp(
    current_status: &str,
    already_stamped: bool,
    existing_finish_reason: Option<&str>,
    target_status: &str,
    target_finish_reason: &str,
    flow_reason: &str,
    has_flow_mode: bool,
    has_flow_phase_key: bool,
) -> Value {
    if TERMINAL_STATUSES.contains(&current_status) && current_status != target_status {
        return json!({
            "accepted": false,
            "rejectKind": "status_rewrite",
        });
    }
    let first = !already_stamped;
    if already_stamped {
        if let Some(ex) = existing_finish_reason {
            if !ex.is_empty() && ex != target_finish_reason {
                return json!({
                    "accepted": false,
                    "rejectKind": "finish_reason_rewrite",
                });
            }
        }
    }
    let set_flow = !flow_reason.is_empty() || has_flow_mode || has_flow_phase_key;
    let flow_stop_reason = if !flow_reason.is_empty() {
        flow_reason
    } else {
        target_finish_reason
    };
    json!({
        "accepted": true,
        "first": first,
        "setFlow": set_flow,
        "flowStopReason": flow_stop_reason,
    })
}

pub fn interruption_reason(verdict: Option<&str>) -> &'static str {
    match verdict {
        Some("unclean") => "process_killed",
        Some("clean") => "manual_restart",
        _ => "server_restart",
    }
}

pub fn normalize_pending_resume_ids(raw_ids: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in raw_ids {
        let cid = match raw {
            Value::Null => String::new(),
            Value::String(s) => s.trim().to_string(),
            other => value_to_py_str(other).trim().to_string(),
        };
        if cid.is_empty() || !seen.insert(cid.clone()) {
            continue;
        }
        out.push(cid);
        if out.len() >= MAX_RECORDED_CONVERSATIONS {
            break;
        }
    }
    out
}

pub fn reaper_safe_wait_s(cap_s: f64, max_silent: f64) -> f64 {
    if max_silent <= 0.0 {
        return cap_s;
    }
    cap_s.min((max_silent - REAPER_WAIT_MARGIN_S).max(REAPER_WAIT_FLOOR_S))
}

pub fn filter_orphan_running_results(
    records: &[Value],
    live_ids: &[String],
    now_ms: i64,
    limit: usize,
) -> Vec<Value> {
    let live: HashSet<&str> = live_ids.iter().map(String::as_str).collect();
    let mut out: Vec<(i64, Value)> = Vec::new();
    for rec in records {
        let Some(map) = rec.as_object() else {
            continue;
        };
        let task_id = map
            .get("key")
            .filter(|v| value_is_truthy(v))
            .or_else(|| map.get("task_id").filter(|v| value_is_truthy(v)))
            .and_then(Value::as_str)
            .unwrap_or("");
        if task_id.is_empty() || live.contains(task_id) {
            continue;
        }
        let completed = map
            .get("completed_at")
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0);
        let age_secs = ((now_ms - completed) as f64 / 1000.0) as i64;
        let conv_id = map.get("conv_id").and_then(Value::as_str).unwrap_or("");
        out.push((
            age_secs,
            json!({
                "task_id": task_id,
                "conv_id": conv_id,
                "age_secs": age_secs,
            }),
        ));
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.0));
    out.into_iter().take(limit).map(|(_, v)| v).collect()
}

pub fn extract_last_user_query(messages: &[Value]) -> Value {
    for (i, m) in messages.iter().enumerate().rev() {
        let Some(map) = m.as_object() else {
            continue;
        };
        if map.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = match map.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|b| {
                    b.as_object().and_then(|bo| {
                        if bo.get("type").and_then(Value::as_str) == Some("text") {
                            Some(
                                bo.get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            )
                        } else {
                            None
                        }
                    })
                })
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        return json!({
            "query": bounded_str(&text, 500),
            "index": i as i64,
        });
    }
    json!({
        "query": "",
        "index": -1,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_birth_meta(
    config: Option<&Value>,
    affinity_key: &str,
    reconnectable: bool,
    user_id: Option<&Value>,
    request_id: &str,
    is_conv_attempt: bool,
    turn_id: &str,
    attempt_id: &str,
) -> Value {
    let mut meta = Map::new();
    if let Some(cfg) = config.and_then(Value::as_object) {
        for key in ["model", "preset", "thinkingDepth"] {
            if let Some(v) = cfg.get(key) {
                if value_is_truthy(v) {
                    meta.insert(key.to_string(), v.clone());
                }
            }
        }
    }
    if !affinity_key.is_empty() {
        meta.insert(
            "affinityKey".to_string(),
            Value::String(affinity_key.to_string()),
        );
    }
    if reconnectable {
        meta.insert("reconnectable".to_string(), Value::Bool(true));
    }
    if let Some(uid) = user_id {
        if !uid.is_null() && uid.as_str() != Some("") {
            meta.insert("userId".to_string(), Value::String(value_to_py_str(uid)));
        }
    }
    if !request_id.is_empty() {
        meta.insert(
            "requestId".to_string(),
            Value::String(request_id.to_string()),
        );
    }
    if is_conv_attempt {
        meta.insert("turnId".to_string(), Value::String(turn_id.to_string()));
        meta.insert(
            "attemptId".to_string(),
            Value::String(attempt_id.to_string()),
        );
    }
    Value::Object(meta)
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_public_tool_nudge_evidence(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Array(public_tool_nudge_evidence(
        payload.get("value").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_terminal_state_log_summary(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(terminal_state_log_summary(
        payload.get("finish_reason").and_then(Value::as_str),
        payload.get("model").and_then(Value::as_str),
        payload.get("provider_id").and_then(Value::as_str),
        payload
            .get("content_len")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        payload
            .get("thinking_len")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        payload.get("usage"),
        payload
            .get("api_rounds_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        payload.get("cost"),
        payload
            .get("persisted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )))
}

pub fn rpc_is_post_tool_state_evidence(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(is_post_tool_state_evidence(
        payload.get("event").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_is_post_settlement_observer_event(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(is_post_settlement_observer_event(
        payload.get("task_status").and_then(Value::as_str),
        payload.get("event_type").and_then(Value::as_str),
    )))
}

pub fn rpc_assign_message_ids(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(assign_message_ids(messages))
}

pub fn rpc_find_message_by_id(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let msg_id = payload.get("msg_id").and_then(Value::as_str).unwrap_or("");
    Ok(match find_message_by_id(messages, msg_id) {
        Some(idx) => Value::from(idx),
        None => Value::Null,
    })
}

pub fn rpc_strip_base64_for_snapshot(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Array(strip_base64_for_snapshot(messages)))
}

pub fn rpc_advance_phase_snapshot(payload: &Value) -> RpcResult<Value> {
    Ok(advance_phase_snapshot(
        payload.get("current_phase").filter(|v| !v.is_null()),
        payload
            .get("interrupted_by_compaction")
            .filter(|v| !v.is_null()),
        payload.get("event").unwrap_or(&Value::Null),
        payload
            .get("observed_at")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    ))
}

pub fn rpc_opaque_reasoning_replay_tokens(payload: &Value) -> RpcResult<Value> {
    Ok(Value::from(opaque_reasoning_replay_tokens(
        payload.get("assistant_message").unwrap_or(&Value::Null),
        payload.get("thinking_tokens"),
    )))
}

pub fn rpc_compute_total_prompt_tokens(payload: &Value) -> RpcResult<Value> {
    Ok(Value::from(compute_total_prompt_tokens(
        payload
            .get("prompt_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("cache_write")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("cache_read")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload.get("effective_prompt_tokens"),
    )))
}

pub fn rpc_dispatch_retry_phase_spec(payload: &Value) -> RpcResult<Value> {
    Ok(dispatch_retry_phase_spec(
        payload.get("model").and_then(Value::as_str).unwrap_or(""),
        payload.get("attempt").and_then(Value::as_i64).unwrap_or(0),
        payload.get("reason").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("status_code")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("strict_model")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    ))
}

pub fn rpc_model_request_complete_fields(payload: &Value) -> RpcResult<Value> {
    Ok(model_request_complete_fields(
        payload.get("status").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("usage_value").filter(|v| !v.is_null()),
        payload.get("span_id").and_then(Value::as_str).unwrap_or(""),
        payload.get("model").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("task_provider_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("duration_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload.get("tag").and_then(Value::as_str).unwrap_or(""),
        payload.get("round_num").and_then(Value::as_i64),
        payload
            .get("has_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("error_type_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("error_kind").and_then(Value::as_str),
        payload
            .get("envelope_kind_override")
            .and_then(Value::as_str),
        payload
            .get("error_detail_text")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("error_url")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("error_status_code")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("error_failure_stage")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("error_network_route").filter(|v| !v.is_null()),
    ))
}

pub fn rpc_tool_wire_projection_fields(payload: &Value) -> RpcResult<Value> {
    Ok(tool_wire_projection_fields(
        payload.get("diagnostic").unwrap_or(&Value::Null),
        payload.get("model").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("parent_span_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("dispatch_seq")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload.get("turn").unwrap_or(&Value::Null),
        payload.get("round_num").and_then(Value::as_i64),
    ))
}

pub fn rpc_waiting_phase_fields(payload: &Value) -> RpcResult<Value> {
    let raw_status_kind = payload
        .get("status_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    let status_kind = if !raw_status_kind.is_empty() {
        raw_status_kind
    } else if payload
        .get("has_started_output")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "stream_stalled"
    } else {
        raw_status_kind
    };
    let mut res = waiting_phase_fields(
        status_kind,
        payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("tool_call_elapsed_s")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("cooldown_cause")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("cooldown_until")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        payload
            .get("requires_user_action")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("reset_clock")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("now_epoch")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        payload.get("label").and_then(Value::as_str).unwrap_or(""),
        payload.get("secs").and_then(Value::as_i64).unwrap_or(0),
        payload
            .get("idle_secs")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    );
    if let Some(obj) = res.as_object_mut() {
        obj.insert(
            "resolvedStatusKind".to_string(),
            Value::String(if status_kind.is_empty() {
                "waiting_event".to_string()
            } else {
                status_kind.to_string()
            }),
        );
    }
    Ok(res)
}

pub fn rpc_evaluate_terminal_stamp(payload: &Value) -> RpcResult<Value> {
    let current_status = payload
        .get("current_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let already_stamped = payload
        .get("already_stamped")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let existing_finish_reason = payload
        .get("existing_finish_reason")
        .and_then(Value::as_str);
    let target_status = payload
        .get("target_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_finish_reason = payload
        .get("target_finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let flow_reason = payload
        .get("flow_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_flow_mode = payload
        .get("has_flow_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_flow_phase_key = payload
        .get("has_flow_phase_key")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut res = evaluate_terminal_stamp(
        current_status,
        already_stamped,
        existing_finish_reason,
        target_status,
        target_finish_reason,
        flow_reason,
        has_flow_mode,
        has_flow_phase_key,
    );
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    if let Some(obj) = res.as_object_mut() {
        let accepted = obj
            .get("accepted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !accepted {
            let reject_kind = obj
                .get("rejectKind")
                .and_then(Value::as_str)
                .unwrap_or("finish_reason_rewrite");
            let log_msg = if reject_kind == "status_rewrite" {
                format!("[Task {task_id}] rejected terminal rewrite {current_status} -> {target_status}")
            } else {
                let ex_str = existing_finish_reason.unwrap_or("None");
                format!(
                    "[Task {task_id}] rejected finish-reason rewrite {ex_str} -> {target_finish_reason}"
                )
            };
            obj.insert("rejectLog".to_string(), Value::String(log_msg));
            obj.insert(
                "clearPendingPersistence".to_string(),
                Value::Bool(
                    payload
                        .get("persistence_was_pending")
                        .and_then(Value::as_bool)
                        == Some(false),
                ),
            );
        } else {
            let first = obj.get("first").and_then(Value::as_bool).unwrap_or(false);
            let set_flow = obj.get("setFlow").and_then(Value::as_bool).unwrap_or(false);
            let flow_stop_reason = obj
                .get("flowStopReason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut updates = Map::new();
            updates.insert(
                "status".to_string(),
                Value::String(target_status.to_string()),
            );
            updates.insert(
                "finishReason".to_string(),
                Value::String(target_finish_reason.to_string()),
            );
            updates.insert("_chat_terminal_stamped".to_string(), Value::Bool(true));
            let has_finished_at = payload
                .get("has_finished_at")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_finished_at {
                if let Some(now) = payload.get("now").filter(|v| v.is_number()) {
                    updates.insert("finished_at".to_string(), now.clone());
                }
            }
            if set_flow {
                updates.insert("_flow_phase".to_string(), Value::String("done".to_string()));
                updates.insert(
                    "_flow_stop_reason".to_string(),
                    Value::String(flow_stop_reason),
                );
            }
            obj.insert("taskUpdates".to_string(), Value::Object(updates));
            obj.insert(
                "clearPendingPersistence".to_string(),
                Value::Bool(
                    !first
                        && payload
                            .get("persistence_was_pending")
                            .and_then(Value::as_bool)
                            == Some(false),
                ),
            );
        }
    }
    Ok(res)
}

pub fn rpc_interruption_reason(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(
        interruption_reason(payload.get("verdict").and_then(Value::as_str)).to_string(),
    ))
}

pub fn rpc_normalize_pending_resume_ids(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let raw_ids = payload
        .get("raw_ids")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Array(
        normalize_pending_resume_ids(raw_ids)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn rpc_reaper_safe_wait_s(payload: &Value) -> RpcResult<Value> {
    let cap_s = payload.get("cap_s").and_then(Value::as_f64).unwrap_or(0.0);
    let max_silent = payload
        .get("max_silent")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok(json!(reaper_safe_wait_s(cap_s, max_silent)))
}

pub fn rpc_filter_orphan_running_results(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let live_ids: Vec<String> = payload
        .get("live_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
    Ok(Value::Array(filter_orphan_running_results(
        records, &live_ids, now_ms, limit,
    )))
}

pub fn rpc_extract_last_user_query(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(extract_last_user_query(messages))
}

pub fn rpc_build_birth_meta(payload: &Value) -> RpcResult<Value> {
    Ok(build_birth_meta(
        payload.get("config"),
        payload
            .get("affinity_key")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("reconnectable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("user_id"),
        payload
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("is_conv_attempt")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("turn_id").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("attempt_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assign_ids_remints_earlier_duplicate() {
        let msgs = vec![
            json!({"role": "assistant", "_msgId": "dup-1", "content": "old"}),
            json!({"role": "assistant", "_msgId": "dup-1", "content": "new"}),
        ];
        let out = assign_message_ids(&msgs);
        assert_eq!(out["changed"], true);
        let new_msgs = out["messages"].as_array().unwrap();
        assert_ne!(new_msgs[0]["_msgId"], "dup-1");
        assert_eq!(new_msgs[1]["_msgId"], "dup-1");
        assert_eq!(out["duplicates"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn strip_base64_replaces_image_url_and_strips_replay_sidecars() {
        let msgs = vec![json!({
            "role": "user",
            "_responses_items": [1],
            "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]
        })];
        let stripped = strip_base64_for_snapshot(&msgs);
        assert!(stripped[0].get("_responses_items").is_none());
        assert_eq!(
            stripped[0]["content"][0]["image_url"]["url"],
            "[base64 image, 26 chars]"
        );
    }

    #[test]
    fn phase_snapshot_compacting_resumes_interrupted() {
        let orig = json!({"phase": "working", "detail": "doing stuff", "seq": 4});
        let enter = advance_phase_snapshot(
            Some(&orig),
            None,
            &json!({"type": "phase", "phase": "compacting", "detail": "c"}),
            100,
        );
        assert_eq!(enter["setInterrupted"], true);
        let exit = advance_phase_snapshot(
            Some(&enter["newPhase"]),
            Some(&enter["newInterrupted"]),
            &json!({"type": "compaction_done"}),
            200,
        );
        assert_eq!(exit["installsPhaseSnapshot"], true);
        assert_eq!(exit["newPhase"]["phase"], "working");
        assert_eq!(exit["newPhase"]["emittedAt"], 200);
        assert!(exit["newPhase"].get("seq").is_none());
    }
}
