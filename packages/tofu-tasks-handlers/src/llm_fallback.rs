use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

pub const EXTRA_BILLING_ROUNDS_KEY: &str = "_extra_billing_rounds";
pub const COMPACT_PREFIX_FINGERPRINT_KEY: &str = "_wire_static";
pub const DEFAULT_FALLBACK_MAX_429_ATTEMPTS: i64 = 3;
pub const HARD_MAX_FALLBACK_429_ATTEMPTS: i64 = 16;

const REFUSAL_HINT: &str = concat!(
    "解决办法 / How to fix:\n",
    "• 同一模型通常会再次拒绝同一请求。请切换到其他模型后重试，或删除触发拒绝的内容",
    "（它可能来自工具输出或附件，而不只是你的消息）。\n\n",
    "• Sending the same request to the same model usually gets refused again. ",
    "Switch to another model and retry, or remove the content that triggered ",
    "the refusal (it can come from tool output or attachments, not only your ",
    "message)."
);

const AUTOMATIC_REFUSAL_HINT: &str = concat!(
    "解决办法 / How to fix:\n",
    "• 这是系统自动发起的后续轮次（例如 swarm 汇总），被拒绝的不是你输入的内容。",
    "请切换到其他模型，然后让它继续。\n\n",
    "• This was an automatic follow-up turn (for example a swarm summary); ",
    "nothing you typed was refused. Switch to another model and ask it to ",
    "continue."
);

const GATEWAY_HINT: &str = concat!(
    "解决办法 / How to fix:\n",
    "• 网关的内容策略会对所有模型拦截这段内容，切换模型无效。请删除或改写被拦截的内容",
    "（它可能来自工具输出、抓取的网页或附件）后重试。\n\n",
    "• The gateway content policy blocks this content for every model, so ",
    "switching models will not help. Remove or rephrase the flagged content ",
    "(it can come from tool output, fetched pages or attachments), then retry."
);

const PROVIDER_POLICY_MESSAGE: &str = concat!(
    "服务商拦截了本次组装的请求\n",
    "The provider flagged the assembled request"
);

const PROVIDER_POLICY_HINT: &str = concat!(
    "请先查看已保存的工作和请求详情。若认为此判定有误，可联系服务商；",
    "与该请求无关的工作仍可根据已保存的证据继续。查看会话状态中的 ",
    "resumeOptions，若其中提供 checkpoint_resume，仅在符合服务商策略及",
    "现有授权时使用；会话模型变更是单独的已审计操作，不会自动重发请求。\n\n",
    "Review earlier saved work and the request details. If you believe ",
    "the verdict is an error, contact the provider; unrelated work ",
    "can continue using saved evidence. Inspect the session status and ",
    "its resumeOptions; use checkpoint_resume only if offered and ",
    "consistent with provider policy and existing authority. A session ",
    "model change is a separate audited action, not an automatic resend."
);

const VALID_INITIATORS: &[&str] = &[
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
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

pub fn bounded_text(value: Option<&Value>, maximum: usize) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(v) => value_to_py_str(v).chars().take(maximum).collect(),
    }
}

fn bounded_str(s: &str, maximum: usize) -> String {
    s.chars().take(maximum).collect()
}

pub fn project_usage_for_round_record(usage: &Value) -> Value {
    let Some(map) = usage.as_object() else {
        return Value::Object(Map::new());
    };
    let mut projected = Map::new();
    for (key, value) in map {
        if key == EXTRA_BILLING_ROUNDS_KEY {
            continue;
        }
        if key.starts_with("_wire_") {
            if key == COMPACT_PREFIX_FINGERPRINT_KEY {
                if let Some(s) = value.as_str() {
                    if s.chars().count() <= 128 {
                        projected.insert(key.clone(), value.clone());
                    }
                }
            }
            continue;
        }
        projected.insert(key.clone(), value.clone());
    }
    Value::Object(projected)
}

pub fn response_route_projection(model: Option<&Value>, usage: &Value) -> Map<String, Value> {
    let dispatch = usage
        .as_object()
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);
    let mut projection = Map::new();
    projection.insert("model".to_string(), Value::String(bounded_text(model, 512)));
    let optional_fields: [(&str, &str, usize); 4] = [
        ("resolvedModel", "model", 512),
        ("providerId", "provider_id", 160),
        ("keyName", "key", 160),
        ("keyTail", "key_tail", 32),
    ];
    for (field, key, maximum) in optional_fields {
        let text = bounded_text(dispatch.and_then(|d| d.get(key)), maximum);
        if !text.is_empty() {
            projection.insert(field.to_string(), Value::String(text));
        }
    }
    projection
}

pub fn subscription_attribution(usage: &Value) -> Map<String, Value> {
    let dispatch = usage
        .as_object()
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object);
    let mut projection = Map::new();
    for (field, key, maximum) in [
        ("accountId", "account_id", 40usize),
        ("subscriptionProvider", "subscription_provider", 32usize),
    ] {
        let text = bounded_text(dispatch.and_then(|d| d.get(key)), maximum);
        if !text.is_empty() {
            projection.insert(field.to_string(), Value::String(text));
        }
    }
    projection
}

pub fn build_charge_record(
    usage: &Value,
    model: Option<&Value>,
    round_id: &Value,
    tag: &str,
    response_authoring: bool,
) -> Value {
    let mut record = Map::new();
    record.insert("round".to_string(), round_id.clone());
    record.insert(
        "usageReceiptId".to_string(),
        Value::String(Uuid::new_v4().simple().to_string()),
    );
    record.insert(
        "model".to_string(),
        model.cloned().unwrap_or(Value::String(String::new())),
    );
    record.insert("usage".to_string(), project_usage_for_round_record(usage));
    record.insert("tag".to_string(), Value::String(tag.to_string()));
    let route = response_route_projection(model, usage);
    if let Some(pid) = route.get("providerId") {
        if value_is_truthy(pid) {
            record.insert("providerId".to_string(), pid.clone());
        }
    }
    for (k, v) in subscription_attribution(usage) {
        record.insert(k, v);
    }
    if !response_authoring {
        record.insert("responseAuthoring".to_string(), Value::Bool(false));
    }
    Value::Object(record)
}

pub fn build_round_usage_projection(
    round_num: &Value,
    model: Option<&Value>,
    usage: &Value,
    tag: &str,
    response_authoring: bool,
    tokens_in: i64,
    tokens_out: i64,
) -> Value {
    let route = response_route_projection(model, usage);
    let provider_id = route
        .get("providerId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut effective_tokens_in = tokens_in;
    if let Some(raw_eff) = usage
        .as_object()
        .and_then(|u| u.get("effective_prompt_tokens"))
    {
        if let Some(eff) = parse_nonneg_int(raw_eff) {
            if eff > 0 {
                effective_tokens_in = eff;
            }
        }
    }

    let last_round_usage = if response_authoring {
        let mut lru = Map::new();
        lru.insert("round".to_string(), round_num.clone());
        for (k, v) in &route {
            lru.insert(k.clone(), v.clone());
        }
        lru.insert("tag".to_string(), Value::String(bounded_str(tag, 80)));
        lru.insert("tokensIn".to_string(), Value::from(effective_tokens_in));
        lru.insert("tokensOut".to_string(), Value::from(tokens_out));
        if let Some(res) = usage
            .as_object()
            .and_then(|u| u.get("_reasoning_resolution"))
            .and_then(Value::as_object)
        {
            let mut rr = Map::new();
            for key in [
                "requested",
                "effective",
                "reason",
                "source",
                "requestedValue",
                "actualMode",
                "actualValue",
            ] {
                if let Some(s) = res.get(key).and_then(Value::as_str) {
                    rr.insert(key.to_string(), Value::String(bounded_str(s, 160)));
                }
            }
            lru.insert("reasoningResolution".to_string(), Value::Object(rr));
        }
        Value::Object(lru)
    } else {
        Value::Null
    };

    json!({
        "tokensIn": effective_tokens_in,
        "tokensOut": tokens_out,
        "providerId": provider_id,
        "projectedUsage": project_usage_for_round_record(usage),
        "lastRoundUsage": last_round_usage,
    })
}

fn parse_nonneg_int(v: &Value) -> Option<i64> {
    match v {
        Value::Null => Some(0),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.max(0))
            } else {
                n.as_f64().map(|f| (f as i64).max(0))
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok().map(|i| i.max(0)),
        _ => None,
    }
}

pub fn resolve_initiator(message: &Value) -> &'static str {
    let Some(map) = message.as_object() else {
        return "human";
    };
    match map.get("_initiator") {
        None | Some(Value::Null) => match map.get("origin") {
            None | Some(Value::Null) => "human",
            Some(origin) => {
                let init = origin
                    .as_object()
                    .and_then(|o| o.get("initiator"))
                    .and_then(Value::as_str);
                match init {
                    Some(s) => VALID_INITIATORS
                        .iter()
                        .copied()
                        .find(|v| *v == s)
                        .unwrap_or("unknown"),
                    None => "unknown",
                }
            }
        },
        Some(Value::String(s)) => {
            if s == "unknown" {
                "unknown"
            } else {
                VALID_INITIATORS
                    .iter()
                    .copied()
                    .find(|v| *v == s.as_str())
                    .unwrap_or("unknown")
            }
        }
        Some(_) => "unknown",
    }
}

pub fn is_request_message(message: &Value) -> bool {
    let Some(map) = message.as_object() else {
        return false;
    };
    if map.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    for key in [
        "_isMeta",
        "_contextComposer",
        "_isVuDirective",
        "_isVirtualUser",
    ] {
        if map.get(key).is_some_and(value_is_truthy) {
            return false;
        }
    }
    if map.get("_containsHumanSteer").is_some_and(value_is_truthy) {
        return true;
    }
    if map.get("_isInboxInject").is_some_and(value_is_truthy) {
        return false;
    }
    let actor = match map.get("_sourceActor") {
        None => Some("human"),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    if !matches!(actor, Some("human") | Some("operator")) {
        return false;
    }
    map.get("_turnId").is_some_and(value_is_truthy)
        || matches!(resolve_initiator(message), "human" | "operator")
}

pub fn is_human_message(message: &Value) -> bool {
    is_request_message(message)
        && (message
            .as_object()
            .and_then(|m| m.get("_containsHumanSteer"))
            .is_some_and(value_is_truthy)
            || matches!(resolve_initiator(message), "human" | "operator"))
}

pub fn turn_input_is_automatic(messages: &[Value]) -> bool {
    for message in messages.iter().rev() {
        let Some(map) = message.as_object() else {
            continue;
        };
        if map.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if ["_isMeta", "_contextComposer", "_isInboxInject"]
            .iter()
            .any(|k| map.get(*k).is_some_and(value_is_truthy))
        {
            continue;
        }
        return !is_human_message(message);
    }
    false
}

pub fn build_model_refusal_envelope_spec(
    model: &str,
    category: &str,
    explanation: &str,
    error_str: &str,
    automatic: bool,
    fallback_note: &str,
) -> Value {
    let reason = if !category.is_empty() {
        format!("category: {category}")
    } else {
        "no category reported".to_string()
    };
    let label = if !model.is_empty() {
        model
    } else {
        "The model"
    };
    let mut parts = vec![format!("{label} declined the request ({reason}).")];
    if !fallback_note.is_empty() {
        parts.push(fallback_note.to_string());
    }
    if !explanation.is_empty() {
        parts.push(explanation.to_string());
    }
    json!({
        "kind": "content_filter",
        "detail": parts.join(" "),
        "model": model,
        "context": "model-refusal",
        "source": "llm-stream",
        "raw": error_str,
        "title_key": "err.k.content_filter.titleRefusal",
        "hint": if automatic { AUTOMATIC_REFUSAL_HINT } else { REFUSAL_HINT },
        "hint_key": if automatic {
            "err.k.content_filter.hintRefusalAutomatic"
        } else {
            "err.k.content_filter.hintRefusal"
        },
    })
}

pub fn build_gateway_block_envelope_spec(
    is_provider_input_policy: bool,
    error_str: &str,
    model: &str,
) -> Value {
    if is_provider_input_policy {
        json!({
            "kind": "content_filter",
            "message": PROVIDER_POLICY_MESSAGE,
            "detail": error_str,
            "model": model,
            "context": "provider-input-policy",
            "source": "llm-stream",
            "raw": error_str,
            "hint": PROVIDER_POLICY_HINT,
            "extensions": {"providerErrorCode": "invalid_prompt"},
        })
    } else {
        json!({
            "kind": "content_filter",
            "detail": error_str,
            "model": model,
            "context": "gateway-content-filter",
            "source": "llm-stream",
            "raw": error_str,
            "hint": GATEWAY_HINT,
            "hint_key": "err.k.content_filter.hintGateway",
        })
    }
}

pub fn fallback_max_429_attempts(raw_value: Option<&Value>) -> i64 {
    let Some(v) = raw_value else {
        return DEFAULT_FALLBACK_MAX_429_ATTEMPTS;
    };
    if v.is_null() || v.is_boolean() {
        return DEFAULT_FALLBACK_MAX_429_ATTEMPTS;
    }
    let parsed = match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                n.as_f64().map(|f| f as i64)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(p) => p.clamp(1, HARD_MAX_FALLBACK_429_ATTEMPTS),
        None => DEFAULT_FALLBACK_MAX_429_ATTEMPTS,
    }
}

pub fn get_pool_rescue_model(llm_model: &str, failed_models: &[String]) -> String {
    let candidate = llm_model.trim();
    if candidate.is_empty() {
        return String::new();
    }
    let failed: HashSet<&str> = failed_models.iter().map(String::as_str).collect();
    if failed.contains(candidate) {
        String::new()
    } else {
        candidate.to_string()
    }
}

pub fn should_flag_empty_stop_for_retry(
    assistant_msg: &Value,
    finish_reason: Option<&str>,
    task_aborted: bool,
    task_has_error: bool,
    usage_has_stream_anomaly: bool,
) -> bool {
    if finish_reason != Some("stop") {
        return false;
    }
    if task_aborted || task_has_error {
        return false;
    }
    let Some(msg) = assistant_msg.as_object() else {
        return false;
    };
    if msg.get("tool_calls").is_some_and(value_is_truthy) {
        return false;
    }
    let content_trimmed = msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !content_trimmed.is_empty() {
        return false;
    }
    if usage_has_stream_anomaly {
        return false;
    }
    true
}

/// Deterministic Python-compatible sorted-key JSON serialization (matching
/// `json.dumps(v, sort_keys=True, ensure_ascii=False)` or compact separators).
pub fn canonical_json_string(value: &Value, compact: bool) -> String {
    let mut out = String::new();
    write_canonical_json(value, compact, &mut out);
    out
}

fn write_canonical_json(value: &Value, compact: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(if compact { "," } else { ", " });
                }
                write_canonical_json(item, compact, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            out.push('{');
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push_str(if compact { "," } else { ", " });
                }
                if let Ok(encoded_k) = serde_json::to_string(k) {
                    out.push_str(&encoded_k);
                } else {
                    out.push_str("\"\"");
                }
                out.push_str(if compact { ":" } else { ": " });
                write_canonical_json(v, compact, out);
            }
            out.push('}');
        }
    }
}

pub fn history_digest(messages: &Value) -> String {
    let blob = canonical_json_string(messages, false);
    let mut hasher = Sha256::new();
    hasher.update(blob.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn appended_rows_are_tool_rounds(rows: &[Value]) -> bool {
    if rows.is_empty() {
        return false;
    }
    rows.iter().all(|row| {
        let Some(map) = row.as_object() else {
            return false;
        };
        let role = map.get("role").and_then(Value::as_str);
        role == Some("tool")
            || (role == Some("assistant") && map.get("tool_calls").is_some_and(value_is_truthy))
    })
}

pub fn retry_primary_for_messages(
    refused_history_length: Option<&Value>,
    refused_history_digest: &str,
    refusal_skip_left: Option<&Value>,
    messages: &[Value],
) -> bool {
    let length =
        refused_history_length.and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    let skip_truthy = refusal_skip_left.is_some_and(value_is_truthy);
    if let Some(len) = length {
        if len >= 0
            && (len as usize) < messages.len()
            && !refused_history_digest.is_empty()
            && skip_truthy
        {
            let prefix = Value::Array(messages[..len as usize].to_vec());
            if history_digest(&prefix) == refused_history_digest
                && appended_rows_are_tool_rounds(&messages[len as usize..])
            {
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_switch_back(
    fallback_kind: &str,
    fallback_from: &str,
    fallback_model: &str,
    refused_history_length: Option<&Value>,
    refused_history_digest: &str,
    refusal_skip_left: Option<&Value>,
    round_num: i64,
    messages: &[Value],
) -> Value {
    if fallback_kind != "content_filter" {
        return Value::Bool(false);
    }
    let destination = fallback_from.trim();
    let source = fallback_model.trim();
    if destination.is_empty() || source.is_empty() || destination == source {
        return Value::Bool(false);
    }
    if !retry_primary_for_messages(
        refused_history_length,
        refused_history_digest,
        refusal_skip_left,
        messages,
    ) {
        return Value::Bool(false);
    }
    json!({
        "source": source,
        "destination": destination,
        "kind": "primary_retry",
        "direction": "primary",
        "reason": format!(
            "The refusal applies to one request; round {} returns to the primary model.",
            round_num + 1
        ),
        "detail_key": "stream.phase.refusalSwitchback",
        "round_num": round_num,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decide_request_model(
    model: &str,
    disable_model_fallback: bool,
    fallback_kind: &str,
    fallback_from: &str,
    fallback_model: &str,
    refused_history_length: Option<&Value>,
    refused_history_digest: &str,
    refusal_skip_left: Option<&Value>,
    messages: &[Value],
    existing_decision: Option<&Value>,
) -> Value {
    let messages_val = Value::Array(messages.to_vec());
    if let Some(dec) = existing_decision.and_then(Value::as_object) {
        let dec_model = dec.get("model").and_then(Value::as_str).unwrap_or("");
        let dec_digest = dec
            .get("exempt_history_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        if dec_digest.is_empty() || dec_digest == history_digest(&messages_val) {
            return json!({
                "reuse_existing": true,
                "model": dec_model,
                "exempt_history_digest": dec_digest,
            });
        }
    }
    let mut chosen = model.to_string();
    if !disable_model_fallback {
        let primary = fallback_from.trim();
        let fallback = fallback_model.trim();
        if !primary.is_empty()
            && !fallback.is_empty()
            && primary != fallback
            && fallback_kind == "content_filter"
        {
            if retry_primary_for_messages(
                refused_history_length,
                refused_history_digest,
                refusal_skip_left,
                messages,
            ) {
                chosen = primary.to_string();
            } else {
                return json!({
                    "reuse_existing": false,
                    "model": fallback,
                    "exempt_history_digest": history_digest(&messages_val),
                });
            }
        }
    }
    json!({
        "reuse_existing": false,
        "model": chosen,
        "exempt_history_digest": "",
    })
}

pub fn build_model_switch_plan(
    source: &str,
    destination: &str,
    kind: &str,
    reason: &str,
    detail_key: Option<&str>,
    detail_args: Option<&Value>,
    direction: &str,
) -> Value {
    let default_args = json!({"model": source, "fallback": destination});
    let resolved_args = detail_args
        .filter(|v| value_is_truthy(v))
        .cloned()
        .unwrap_or(default_args);
    let (phase_detail, phase_key, phase_args) = if direction == "primary" {
        (
            format!("模型 {source} 拒绝仅针对该次请求 — 本轮重试 {destination}…"),
            Some(
                detail_key
                    .unwrap_or("stream.phase.refusalSwitchback")
                    .to_string(),
            ),
            Some(resolved_args),
        )
    } else if let Some(dk) = detail_key.filter(|s| !s.is_empty()) {
        (
            format!("⚠️ 模型 {source} 拒绝回答 — 已自动改用 {destination} 重新生成…"),
            Some(dk.to_string()),
            Some(resolved_args),
        )
    } else {
        (
            format!("⚠️ 模型 {source} 请求失败 — 已自动回退到 {destination} 继续生成…"),
            None,
            None,
        )
    };
    let bounded_reason = bounded_str(reason, 300);
    let mut phase_kwargs = Map::new();
    phase_kwargs.insert("detail".to_string(), Value::String(phase_detail.clone()));
    if let Some(ref pk) = phase_key {
        phase_kwargs.insert("detailKey".to_string(), Value::String(pk.clone()));
    }
    if let Some(ref pa) = phase_args {
        phase_kwargs.insert("detailArgs".to_string(), pa.clone());
    }
    json!({
        "phaseDetail": phase_detail,
        "phaseDetailKey": phase_key,
        "phaseDetailArgs": phase_args,
        "phaseKwargs": Value::Object(phase_kwargs),
        "eventKwargs": {
            "fallbackModel": destination,
            "fallbackFrom": source,
            "fallbackKind": kind,
            "fallbackReason": bounded_reason,
        },
        "fallbackReason": bounded_reason,
        "stamps": {
            "_fallback_model": destination,
            "_fallback_from": source,
            "_fallback_reason": bounded_reason,
            "_fallback_kind": kind,
        },
    })
}

pub fn build_invalid_image_envelope_spec(error_str: &str, model: &str, round_num: i64) -> Value {
    let bounded = bounded_str(error_str, 300);
    let (hint_cn, hint_en, hint_key) = if bounded.to_lowercase().contains("many-image") {
        (
            "过多大图。同时发送 5 张以上图片时，每张需小于 2000×2000像素。请压缩或删除部分图片。",
            "Too many large images. When sending 5+ images, each must be under 2000×2000 pixels. Please resize or remove some images.",
            "err.k.invalid_image.hintMany",
        )
    } else {
        (
            "会话中某张图片超过了 API 大小限制。请使用更小的图片或删除过大的图片。",
            "One or more images in this conversation exceed the API size limit. Please use a smaller image or remove the oversized image.",
            "err.k.invalid_image.hintSize",
        )
    };
    json!({
        "kind": "invalid_image",
        "hint": format!("解决办法 / How to fix:\n• {hint_cn}\n\n• {hint_en}"),
        "hint_key": hint_key,
        "detail": bounded,
        "model": model,
        "context": format!("round-{round_num}"),
        "source": "llm-stream",
        "raw": error_str,
    })
}

pub fn build_failed_fallback_context(
    original_model: &str,
    fallback_model: &str,
    round_num: i64,
    has_blocked_error: bool,
    blocked_error_str: Option<&str>,
    blocked_error_stage: Option<&str>,
    primary_permission_refused: bool,
) -> Value {
    let context = if primary_permission_refused {
        format!("primary-permission ({original_model}→{fallback_model})")
    } else if has_blocked_error {
        format!("fallback-unrepresentable ({original_model}→{fallback_model})")
    } else {
        format!("both-failed ({original_model}→{fallback_model})")
    };
    let mut updates = Map::new();
    updates.insert("autoRetryExhausted".to_string(), Value::Bool(true));
    updates.insert("fallbackFailed".to_string(), Value::Bool(true));
    updates.insert(
        "fallbackFrom".to_string(),
        Value::String(original_model.to_string()),
    );
    updates.insert(
        "fallbackModel".to_string(),
        Value::String(fallback_model.to_string()),
    );
    if has_blocked_error {
        updates.insert(
            "fallbackDetail".to_string(),
            Value::String(blocked_error_str.unwrap_or("").to_string()),
        );
        if let Some(stage) = blocked_error_stage {
            updates.insert(
                "fallbackFailureStage".to_string(),
                Value::String(stage.to_string()),
            );
        }
        updates.insert("fallbackProviderReached".to_string(), Value::Bool(false));
    }
    let result_model = if has_blocked_error {
        original_model
    } else {
        fallback_model
    };
    let exit_reason = if has_blocked_error {
        format!("fallback_unrepresentable_round_{round_num}")
    } else {
        format!("both_models_failed_round_{round_num}")
    };
    json!({
        "context": context,
        "envelopeModel": result_model,
        "envelopeUpdates": Value::Object(updates),
        "resultModel": result_model,
        "loopExitReason": exit_reason,
    })
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_project_usage_for_round_record(payload: &Value) -> RpcResult<Value> {
    let usage = payload.get("usage").unwrap_or(&Value::Null);
    Ok(project_usage_for_round_record(usage))
}

pub fn rpc_response_route_projection(payload: &Value) -> RpcResult<Value> {
    let usage = payload.get("usage").unwrap_or(&Value::Null);
    Ok(Value::Object(response_route_projection(
        payload.get("model"),
        usage,
    )))
}

pub fn rpc_subscription_attribution(payload: &Value) -> RpcResult<Value> {
    let usage = payload.get("usage").unwrap_or(&Value::Null);
    Ok(Value::Object(subscription_attribution(usage)))
}

pub fn rpc_build_charge_record(payload: &Value) -> RpcResult<Value> {
    let usage = payload.get("usage").unwrap_or(&Value::Null);
    let round_id = payload.get("round_id").unwrap_or(&Value::Null);
    let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("");
    let response_authoring = payload
        .get("response_authoring")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok(build_charge_record(
        usage,
        payload.get("model"),
        round_id,
        tag,
        response_authoring,
    ))
}

pub fn rpc_build_round_usage_projection(payload: &Value) -> RpcResult<Value> {
    let round_num = payload.get("round_num").unwrap_or(&Value::Null);
    let usage = payload.get("usage").unwrap_or(&Value::Null);
    let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("");
    let response_authoring = payload
        .get("response_authoring")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let tokens_in = payload
        .get("tokens_in")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let tokens_out = payload
        .get("tokens_out")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(build_round_usage_projection(
        round_num,
        payload.get("model"),
        usage,
        tag,
        response_authoring,
        tokens_in,
        tokens_out,
    ))
}

pub fn rpc_turn_input_is_automatic(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Bool(turn_input_is_automatic(messages)))
}

pub fn rpc_build_model_refusal_envelope_spec(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let category = payload
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("");
    let explanation = payload
        .get("explanation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let error_str = payload
        .get("error_str")
        .and_then(Value::as_str)
        .unwrap_or("");
    let automatic = payload
        .get("automatic")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fallback_note = payload
        .get("fallback_note")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(build_model_refusal_envelope_spec(
        model,
        category,
        explanation,
        error_str,
        automatic,
        fallback_note,
    ))
}

pub fn rpc_build_gateway_block_envelope_spec(payload: &Value) -> RpcResult<Value> {
    let is_provider_input_policy = payload
        .get("is_provider_input_policy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error_str = payload
        .get("error_str")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(build_gateway_block_envelope_spec(
        is_provider_input_policy,
        error_str,
        model,
    ))
}

pub fn rpc_fallback_max_429_attempts(payload: &Value) -> RpcResult<Value> {
    Ok(Value::from(fallback_max_429_attempts(
        payload.get("raw_value"),
    )))
}

pub fn rpc_get_pool_rescue_model(payload: &Value) -> RpcResult<Value> {
    let llm_model = payload
        .get("llm_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let failed_models: Vec<String> = payload
        .get("failed_models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(get_pool_rescue_model(
        llm_model,
        &failed_models,
    )))
}

pub fn rpc_should_flag_empty_stop_for_retry(payload: &Value) -> RpcResult<Value> {
    let assistant_msg = payload.get("assistant_msg").unwrap_or(&Value::Null);
    let finish_reason = payload.get("finish_reason").and_then(Value::as_str);
    let task_aborted = payload
        .get("task_aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let task_has_error = payload
        .get("task_has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let usage_has_stream_anomaly = payload
        .get("usage_has_stream_anomaly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Value::Bool(should_flag_empty_stop_for_retry(
        assistant_msg,
        finish_reason,
        task_aborted,
        task_has_error,
        usage_has_stream_anomaly,
    )))
}

pub fn rpc_history_digest(payload: &Value) -> RpcResult<Value> {
    let messages = payload
        .get("messages")
        .ok_or_else(|| RpcError::invalid_input("missing messages"))?;
    Ok(Value::String(history_digest(messages)))
}

pub fn rpc_retry_primary_for_messages(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let digest = payload
        .get("refused_history_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::Bool(retry_primary_for_messages(
        payload.get("refused_history_length"),
        digest,
        payload.get("refusal_skip_left"),
        messages,
    )))
}

pub fn rpc_prepare_switch_back(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(prepare_switch_back(
        payload
            .get("fallback_kind")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("fallback_from")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("fallback_model")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("refused_history_length"),
        payload
            .get("refused_history_digest")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("refusal_skip_left"),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        messages,
    ))
}

pub fn rpc_decide_request_model(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(decide_request_model(
        payload.get("model").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("disable_model_fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("fallback_kind")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("fallback_from")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("fallback_model")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("refused_history_length"),
        payload
            .get("refused_history_digest")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("refusal_skip_left"),
        messages,
        payload.get("existing_decision"),
    ))
}

pub fn rpc_build_model_switch_plan(payload: &Value) -> RpcResult<Value> {
    Ok(build_model_switch_plan(
        payload.get("source").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("destination")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("kind").and_then(Value::as_str).unwrap_or(""),
        payload.get("reason").and_then(Value::as_str).unwrap_or(""),
        payload.get("detail_key").and_then(Value::as_str),
        payload.get("detail_args"),
        payload
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or("fallback"),
    ))
}

pub fn rpc_build_invalid_image_envelope_spec(payload: &Value) -> RpcResult<Value> {
    Ok(build_invalid_image_envelope_spec(
        payload
            .get("error_str")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("model").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    ))
}

pub fn rpc_build_failed_fallback_context(payload: &Value) -> RpcResult<Value> {
    Ok(build_failed_fallback_context(
        payload
            .get("original_model")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("fallback_model")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload
            .get("has_blocked_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("blocked_error_str").and_then(Value::as_str),
        payload.get("blocked_error_stage").and_then(Value::as_str),
        payload
            .get("primary_permission_refused")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_usage_strips_extra_and_wire_except_compact_static() {
        let usage = json!({
            "input_tokens": 100,
            "_extra_billing_rounds": [{"usage": {}}],
            "_wire_messages": ["big"],
            "_wire_static": "abc123",
            "_wire_other": "drop"
        });
        let proj = project_usage_for_round_record(&usage);
        assert_eq!(proj["input_tokens"], 100);
        assert_eq!(proj["_wire_static"], "abc123");
        assert!(proj.get("_extra_billing_rounds").is_none());
        assert!(proj.get("_wire_messages").is_none());
        assert!(proj.get("_wire_other").is_none());
    }

    #[test]
    fn retry_primary_skips_exact_refused_prefix_plus_tool_round() {
        let prefix = vec![json!({"role": "user", "content": "hi"})];
        let digest = history_digest(&Value::Array(prefix.clone()));
        let mut msgs = prefix;
        msgs.push(json!({"role": "assistant", "tool_calls": [{"id": "1"}]}));
        msgs.push(json!({"role": "tool", "content": "ok"}));
        assert!(!retry_primary_for_messages(
            Some(&json!(1)),
            &digest,
            Some(&json!(1)),
            &msgs
        ));
        // Without skip left -> must retry primary
        assert!(retry_primary_for_messages(
            Some(&json!(1)),
            &digest,
            Some(&json!(0)),
            &msgs
        ));
    }

    #[test]
    fn fallback_429_budget_clamps() {
        assert_eq!(fallback_max_429_attempts(None), 3);
        assert_eq!(fallback_max_429_attempts(Some(&json!(true))), 3);
        assert_eq!(fallback_max_429_attempts(Some(&json!(0))), 1);
        assert_eq!(fallback_max_429_attempts(Some(&json!(999))), 16);
    }
}
