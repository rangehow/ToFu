//! Pure-Rust native-agent stdio protocol validators, frame bounds, schema checks,
//! checkpoint identity/digest/reconciliation, model header/pricing validators,
//! and run configuration admission.
//!
//! Mirrors pure validation & protocol state-check logic in
//! `lib/agent_core/native_process.py` and `lib/agent_core/native_model_control.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::limits::{parse_exact_nonneg_f64, parse_exact_u64};
use crate::progress::python_json_dumps_utf8_compact;
use crate::CoreError;

pub const NATIVE_STDIO_CONTRACT: &str = "tofu.native-agent-stdio/v1";

pub const APPROVAL_AUTHORITIES: &[&str] = &[
    "human",
    "auto_write_mode",
    "agent_adjudicator",
    "agent_git_guard_ack",
    "agent_git_guard_solo",
    "git_safe_write",
];

pub const MODEL_DISPATCH_FORBIDDEN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "proxy-authorization",
];

const USAGE_NESTED_KEYS: &[&str] = &[
    "prompt_tokens_details",
    "completion_tokens_details",
    "input_tokens_details",
    "output_tokens_details",
    "cache_creation",
];

// ── Simple config & budget validators ────────────────────────────────

pub fn valid_ack_budget(profile: &Map<String, Value>) -> bool {
    let Some(val) = profile.get("ack_ms") else {
        return false;
    };
    if val.is_null() {
        return true;
    }
    parse_exact_u64(val).is_some_and(|n| n > 0)
}

pub fn validate_budget(
    binary_bytes: &Value,
    configuration_bytes: &Value,
    frame_bytes: &Value,
    shutdown_seconds: &Value,
) -> Result<(), CoreError> {
    for v in [binary_bytes, configuration_bytes, frame_bytes] {
        if parse_exact_u64(v).is_none_or(|n| n == 0) {
            return Err(CoreError::typed(
                "NativeConfigurationError",
                "native byte/count budgets must be positive integers",
            ));
        }
    }
    let ss = parse_exact_nonneg_f64(shutdown_seconds);
    if ss.is_none_or(|f| !(f > 0.0 && f.is_finite())) {
        return Err(CoreError::typed(
            "NativeConfigurationError",
            "native shutdown budget must be finite and positive",
        ));
    }
    Ok(())
}

pub fn validate_progress_limits(
    no_progress_rounds: &Value,
    nonretryable_failure_rounds: &Value,
) -> Result<(), CoreError> {
    let a = parse_exact_u64(no_progress_rounds);
    let b = parse_exact_u64(nonretryable_failure_rounds);
    match (a, b) {
        (Some(x), Some(y)) if x > 0 || y > 0 => Ok(()),
        _ => Err(CoreError::value(
            "native progress requires explicit enabled limits",
        )),
    }
}

pub fn validate_tool_order_plan(plan: &Value) -> Result<Map<String, Value>, CoreError> {
    let err = || CoreError::value("native tool order maps call IDs to unique earlier call IDs");
    let obj = plan.as_object().ok_or_else(err)?;
    let mut out = Map::with_capacity(obj.len());
    for (call, earlier) in obj {
        if call.is_empty() {
            return Err(err());
        }
        let arr = earlier.as_array().ok_or_else(err)?;
        let mut seen = HashSet::with_capacity(arr.len());
        let mut items = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str().filter(|s| !s.is_empty()).ok_or_else(err)?;
            if !seen.insert(s) {
                return Err(err());
            }
            items.push(Value::String(s.to_owned()));
        }
        out.insert(call.clone(), Value::Array(items));
    }
    Ok(out)
}

// ── Checkpoint digest & tool reconciliation ──────────────────────────

pub fn checkpoint_state_digest(state: &Value) -> String {
    let encoded = python_json_dumps_utf8_compact(state);
    hex::encode(Sha256::digest(encoded.as_bytes()))
}

pub fn approval_proof(name: &Value, arguments: &Value, caller: &Value) -> String {
    let arr = Value::Array(vec![name.clone(), arguments.clone(), caller.clone()]);
    python_json_dumps_utf8_compact(&arr)
}

pub fn reconciled_tool_observations(state: &Value, result: &Value) -> Result<Value, CoreError> {
    let err = || CoreError::value("native reconciliation requires ordered exact tool observations");
    let messages = state
        .as_object()
        .and_then(|o| o.get("messages"))
        .and_then(Value::as_array)
        .ok_or_else(err)?;
    let calls = messages
        .last()
        .and_then(Value::as_object)
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(err)?;
    let rows = result.as_array().ok_or_else(err)?;
    if rows.len() != calls.len() {
        return Err(err());
    }
    let mut ids = HashSet::with_capacity(calls.len());
    for (row, call) in rows.iter().zip(calls.iter()) {
        let cid = call
            .as_object()
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(err)?;
        if !ids.insert(cid) {
            return Err(err());
        }
        let ro = row.as_object().ok_or_else(err)?;
        if ro.len() != 2
            || !ro.contains_key("call_id")
            || !ro.contains_key("content")
            || ro.get("call_id").and_then(Value::as_str) != Some(cid)
        {
            return Err(err());
        }
    }
    Ok(result.clone())
}

// ── Schema validators (usage summary, model content, retry, committed) ─

pub fn validate_usage_summary(summary: &Value) -> Result<Value, CoreError> {
    let invalid = || CoreError::value("native terminal usage summary invalid");
    let obj = summary.as_object().ok_or_else(invalid)?;
    if obj.len() != 2 {
        return Err(invalid());
    }
    if obj.get("profile").and_then(Value::as_str) != Some("tofu.additive-usage/u64-f64-v1") {
        return Err(invalid());
    }
    let counts = obj
        .get("counts")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    for (k, v) in counts {
        if k.starts_with('_') {
            return Err(invalid());
        }
        if USAGE_NESTED_KEYS.contains(&k.as_str()) {
            if let Some(sub) = v.as_object() {
                for (sk, sv) in sub {
                    if sk.starts_with('_') {
                        return Err(invalid());
                    }
                    if parse_exact_nonneg_f64(sv).is_none() {
                        return Err(invalid());
                    }
                }
            } else if parse_exact_nonneg_f64(v).is_none() {
                return Err(invalid());
            }
        } else if parse_exact_nonneg_f64(v).is_none() {
            return Err(invalid());
        }
    }
    Ok(Value::Object(counts.clone()))
}

pub fn validate_model_content(content: &Value) -> Result<Value, CoreError> {
    let arr = content
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| CoreError::type_err("native model content requires nonempty blocks"))?;
    for block in arr {
        let obj = block
            .as_object()
            .ok_or_else(|| CoreError::type_err("native model content block unsupported"))?;
        match obj.get("type").and_then(Value::as_str) {
            Some("text") => {
                if obj.len() != 2 || !obj.get("text").is_some_and(Value::is_string) {
                    return Err(CoreError::type_err("native model content block invalid"));
                }
            }
            Some("image_url") => {
                if obj.len() != 2 {
                    return Err(CoreError::type_err("native model content block invalid"));
                }
                let iu = obj
                    .get("image_url")
                    .and_then(Value::as_object)
                    .ok_or_else(|| CoreError::type_err("native model content block invalid"))?;
                if !iu
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    return Err(CoreError::type_err("native model content block invalid"));
                }
                for (k, v) in iu {
                    match k.as_str() {
                        "url" => {}
                        "detail" => {
                            if !matches!(v.as_str(), Some("auto" | "low" | "high")) {
                                return Err(CoreError::type_err(
                                    "native model content block invalid",
                                ));
                            }
                        }
                        _ => {
                            return Err(CoreError::type_err("native model content block invalid"));
                        }
                    }
                }
            }
            _ => {
                return Err(CoreError::type_err(
                    "native model content block unsupported",
                ));
            }
        }
    }
    Ok(content.clone())
}

fn validate_terminal_meta_frame(frame: &Value, expected_type: &str, min_attempt: u64) -> bool {
    let Some(obj) = frame.as_object() else {
        return false;
    };
    if obj.len() != 7 {
        return false;
    }
    obj.get("version").and_then(Value::as_str) == Some(NATIVE_STDIO_CONTRACT)
        && obj.get("type").and_then(Value::as_str) == Some(expected_type)
        && obj
            .get("request_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && obj
            .get("owner_user_id")
            .and_then(parse_exact_u64)
            .is_some_and(|n| n >= 1)
        && obj
            .get("task_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && obj
            .get("attempt")
            .and_then(parse_exact_u64)
            .is_some_and(|n| n >= min_attempt)
        && matches!(
            obj.get("status").and_then(Value::as_str),
            Some("done" | "error" | "aborted")
        )
}

pub fn validate_terminal_retry_schema(frame: &Value) -> bool {
    validate_terminal_meta_frame(frame, "terminal_retry", 2)
}

pub fn validate_terminal_committed_schema(frame: &Value) -> bool {
    validate_terminal_meta_frame(frame, "terminal_committed", 1)
}

// ── Model dispatch headers & pricing validators ──────────────────────

fn is_valid_http_header_char(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.'
            | b'^' | b'_' | b'`' | b'|' | b'~'
            | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z'
    )
}

pub fn validate_model_dispatch_headers(values: &Value) -> Result<(), CoreError> {
    let obj = values
        .as_object()
        .ok_or_else(|| CoreError::type_err("native dispatch headers must be an object"))?;
    let mut names = HashSet::with_capacity(obj.len());
    for (name, val) in obj {
        let lower = name.to_lowercase();
        let Some(vstr) = val.as_str() else {
            return Err(CoreError::value("native dispatch headers invalid"));
        };
        if name.is_empty()
            || !names.insert(lower.clone())
            || !name.bytes().all(is_valid_http_header_char)
            || MODEL_DISPATCH_FORBIDDEN_HEADERS.contains(&lower.as_str())
            || vstr.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return Err(CoreError::value("native dispatch headers invalid"));
        }
    }
    Ok(())
}

pub fn validate_model_pricing(values: &Value) -> Result<(), CoreError> {
    let err = || CoreError::value("native resolved price invalid");
    let obj = values.as_object().ok_or_else(err)?;
    const REQUIRED: &[&str] = &[
        "input",
        "output",
        "cache_write_multiplier",
        "cache_read_multiplier",
        "margin",
        "usd_to_cny",
        "prompt_tokens",
        "currency",
    ];
    if obj.len() != REQUIRED.len() || !REQUIRED.iter().all(|k| obj.contains_key(*k)) {
        return Err(err());
    }
    for k in [
        "input",
        "output",
        "cache_write_multiplier",
        "cache_read_multiplier",
        "margin",
    ] {
        parse_exact_nonneg_f64(obj.get(k).ok_or_else(err)?).ok_or_else(err)?;
    }
    let fx = parse_exact_nonneg_f64(obj.get("usd_to_cny").ok_or_else(err)?).ok_or_else(err)?;
    if fx <= 0.0 || !fx.is_finite() {
        return Err(err());
    }
    parse_exact_u64(obj.get("prompt_tokens").ok_or_else(err)?).ok_or_else(err)?;
    if !matches!(
        obj.get("currency").and_then(Value::as_str),
        Some("USD" | "CNY")
    ) {
        return Err(err());
    }
    Ok(())
}

// ── Native stdio control frame validators ────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn validate_approval_request_frame(
    value: &Value,
    protocol_version: &str,
    owner: u64,
    task_id: &str,
    epoch: &str,
    ordinal: u64,
    tools: &Map<String, Value>,
    pending_call_ids: &HashSet<String>,
    pending_count: usize,
    pending_bytes: usize,
    max_receipts: usize,
    max_identity_bytes: usize,
) -> Result<String, CoreError> {
    let obj = value.as_object().ok_or_else(|| {
        CoreError::typed(
            "NativeProcessError",
            "native approval identity/authority differs",
        )
    })?;
    let expected_req_id = format!("{task_id}-approval-{ordinal}");
    let call_id = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
    let rem_ok = match obj.get("remaining_ms") {
        None => false,
        Some(Value::Null) => true,
        Some(v) => parse_exact_u64(v).is_some_and(|n| n > 0),
    };
    let tool_perm = tools
        .get(name)
        .and_then(Value::as_object)
        .and_then(|t| t.get("permission"))
        .and_then(Value::as_str);

    if obj.get("version").and_then(Value::as_str) != Some(protocol_version)
        || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(owner)
        || obj.get("task_id").and_then(Value::as_str) != Some(task_id)
        || obj.get("epoch").and_then(Value::as_str) != Some(epoch)
        || obj.get("request_id").and_then(Value::as_str) != Some(expected_req_id.as_str())
        || call_id.is_empty()
        || !obj.get("arguments").is_some_and(Value::is_object)
        || !rem_ok
        || tool_perm.is_none()
        || tool_perm == Some("read")
        || pending_call_ids.contains(call_id)
    {
        return Err(CoreError::typed(
            "NativeProcessError",
            "native approval identity/authority differs",
        ));
    }
    let proof = approval_proof(
        obj.get("name").unwrap(),
        obj.get("arguments").unwrap(),
        obj.get("caller").unwrap_or(&Value::Null),
    );
    if pending_count >= max_receipts || pending_bytes + proof.len() > max_identity_bytes {
        return Err(CoreError::typed(
            "NativeProcessError",
            "native approval receipt budget exceeded",
        ));
    }
    Ok(proof)
}

#[allow(clippy::too_many_arguments)]
pub fn validate_checkpoint_state_identity(
    state: &Value,
    owner: u64,
    task_id: &str,
    epoch: &str,
    binding: &str,
) -> Result<(), CoreError> {
    let ok = state.as_object().is_some_and(|s| {
        s.get("format").and_then(Value::as_str) == Some("tofu.native-agent-checkpoint/v1")
            && s.get("owner_user_id").and_then(parse_exact_u64) == Some(owner)
            && s.get("task_id").and_then(Value::as_str) == Some(task_id)
            && s.get("epoch").and_then(Value::as_str) == Some(epoch)
            && s.get("binding").and_then(Value::as_str) == Some(binding)
            && s.get("next_round")
                .and_then(parse_exact_u64)
                .is_some_and(|n| n >= 1)
    });
    if !ok {
        return Err(CoreError::typed(
            "NativeProcessError",
            "native checkpoint state identity differs",
        ));
    }
    Ok(())
}

pub fn validate_checkpoint_account_identity(
    account: &Value,
    actor_usage: bool,
    task_id: &str,
) -> Result<(), CoreError> {
    let obj = account.as_object();
    if actor_usage {
        let ok = obj.is_some_and(|a| {
            let actor = a.get("actor_task_id").and_then(Value::as_str);
            let root = a.get("root_task_id").and_then(Value::as_str);
            actor == Some(task_id)
                && root.is_some_and(|r| !r.is_empty() && r != task_id)
                && !a.contains_key("root_tokens")
        });
        if !ok {
            return Err(CoreError::typed(
                "NativeProcessError",
                "native actor checkpoint account identity differs",
            ));
        }
    } else if obj.is_some_and(|a| a.contains_key("actor_task_id")) {
        return Err(CoreError::typed(
            "NativeProcessError",
            "native actor checkpoint requires explicit scope admission",
        ));
    }
    Ok(())
}

pub fn validate_round_identity(
    value: &Value,
    protocol_version: &str,
    owner: u64,
    task_id: &str,
) -> Result<u64, CoreError> {
    let err = || CoreError::typed("NativeProcessError", "native round authority differs");
    let obj = value.as_object().ok_or_else(err)?;
    let round = obj.get("round").and_then(parse_exact_u64).ok_or_else(err)?;
    if obj.get("version").and_then(Value::as_str) != Some(protocol_version)
        || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(owner)
        || obj.get("task_id").and_then(Value::as_str) != Some(task_id)
        || !obj.get("request_id").is_some_and(Value::is_string)
    {
        return Err(err());
    }
    Ok(round)
}

#[allow(clippy::too_many_arguments)]
pub fn validate_model_control_request(
    value: &Value,
    protocol_version: &str,
    owner: u64,
    task_id: &str,
    unbounded_ack: bool,
    pending_tuple: Option<(u64, u64, u64, u64)>,
    next_ordinal: u64,
) -> Result<Value, CoreError> {
    let id_err = || {
        CoreError::typed(
            "NativeProcessError",
            "native model control identity differs",
        )
    };
    let obj = value.as_object().ok_or_else(id_err)?;
    let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
    const BASE: &[&str] = &[
        "version",
        "type",
        "request_id",
        "owner_user_id",
        "task_id",
        "attempt_ordinal",
        "action",
        "input_tokens",
        "max_output_tokens",
        "minimum_output_tokens",
        "expires_monotonic_ns",
    ];
    let expected_len = BASE.len() + if action == "settle" { 2 } else { 0 };
    let has_base = BASE.iter().all(|k| obj.contains_key(*k));
    let has_settle =
        action != "settle" || (obj.contains_key("usage") && obj.contains_key("unsent"));
    if obj.len() != expected_len || !has_base || !has_settle {
        return Err(id_err());
    }
    let attempt_ordinal = obj
        .get("attempt_ordinal")
        .and_then(parse_exact_u64)
        .ok_or_else(id_err)?;
    let input_tokens = obj
        .get("input_tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(id_err)?;
    let max_output = obj
        .get("max_output_tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(id_err)?;
    let min_output = obj
        .get("minimum_output_tokens")
        .and_then(parse_exact_u64)
        .ok_or_else(id_err)?;
    let expires_val = obj.get("expires_monotonic_ns").ok_or_else(id_err)?;
    let expires_ok = if expires_val.is_null() {
        unbounded_ack
    } else {
        parse_exact_u64(expires_val).is_some_and(|n| n > 0)
    };
    if obj.get("version").and_then(Value::as_str) != Some(protocol_version)
        || obj.get("type").and_then(Value::as_str) != Some("model_request")
        || obj.get("task_id").and_then(Value::as_str) != Some(task_id)
        || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(owner)
        || !obj
            .get("request_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        || attempt_ordinal == 0
        || max_output == 0
        || min_output == 0
        || !expires_ok
        || min_output > max_output
    {
        return Err(id_err());
    }
    if action == "reserve" {
        if pending_tuple.is_some() || attempt_ordinal != next_ordinal {
            return Err(CoreError::typed(
                "NativeProcessError",
                "native model reservation order differs",
            ));
        }
    } else {
        let Some(p) = pending_tuple else {
            return Err(CoreError::typed(
                "NativeProcessError",
                "native model lease changed",
            ));
        };
        if p != (attempt_ordinal, input_tokens, max_output, min_output)
            || !matches!(action, "dispatch" | "settle")
        {
            return Err(CoreError::typed(
                "NativeProcessError",
                "native model lease changed",
            ));
        }
    }
    Ok(json!({
        "action": action,
        "attempt_ordinal": attempt_ordinal,
        "input_tokens": input_tokens,
        "max_output_tokens": max_output,
        "minimum_output_tokens": min_output,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn validate_text_delta_frame(
    value: &Value,
    protocol_version: &str,
    owner: u64,
    task_id: &str,
    last_sequence: u64,
    accumulated_bytes: u64,
    byte_limit: Option<u64>,
) -> Result<(u64, u64), CoreError> {
    let err = || CoreError::typed("NativeProcessError", "native text identity/order differs");
    let obj = value.as_object().ok_or_else(err)?;
    let seq = obj
        .get("sequence")
        .and_then(parse_exact_u64)
        .ok_or_else(err)?;
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(err)?;
    let expected_req = format!("{task_id}-text-{seq}");
    if obj.get("version").and_then(Value::as_str) != Some(protocol_version)
        || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(owner)
        || obj.get("task_id").and_then(Value::as_str) != Some(task_id)
        || seq != last_sequence + 1
        || obj.get("request_id").and_then(Value::as_str) != Some(expected_req.as_str())
        || !matches!(
            obj.get("channel").and_then(Value::as_str),
            Some("content" | "reasoning")
        )
    {
        return Err(err());
    }
    let next_bytes = accumulated_bytes + (text.len() as u64);
    if let Some(lim) = byte_limit {
        if next_bytes > lim {
            return Err(CoreError::typed(
                "NativeProcessError",
                "native text output exceeds admission",
            ));
        }
    }
    Ok((seq, next_bytes))
}

#[allow(clippy::too_many_arguments)]
pub fn validate_tool_request_frame(
    value: &Value,
    protocol_version: &str,
    owner: u64,
    task_id: &str,
    handler_names: &HashSet<String>,
    parallel_names: &HashSet<String>,
    concurrent: bool,
) -> Result<(), CoreError> {
    let err = || {
        CoreError::typed(
            "NativeProcessError",
            "native tool request authority differs",
        )
    };
    let obj = value.as_object().ok_or_else(err)?;
    let name = obj.get("name").and_then(Value::as_str).ok_or_else(err)?;
    if obj.get("version").and_then(Value::as_str) != Some(protocol_version)
        || obj.get("owner_user_id").and_then(parse_exact_u64) != Some(owner)
        || obj.get("task_id").and_then(Value::as_str) != Some(task_id)
        || !obj.get("request_id").is_some_and(Value::is_string)
        || !obj.get("arguments").is_some_and(Value::is_object)
        || !handler_names.contains(name)
    {
        return Err(err());
    }
    if let Some(mcid) = obj.get("model_call_id") {
        if !mcid.as_str().is_some_and(|s| !s.is_empty()) {
            return Err(err());
        }
    }
    if (concurrent || parallel_names.contains(name))
        && !obj
            .get("model_call_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        return Err(err());
    }
    if let Some(mr) = obj.get("model_round") {
        parse_exact_u64(mr).ok_or_else(err)?;
    }
    Ok(())
}

/// Validate and normalize the complete `NativeProcessClient.run` `configure` dict!
/// Accepts `config` + boolean capability flags about the Python policy objects,
/// returns the normalized `config` and derived control flags.
pub fn validate_run_configuration(payload: &Map<String, Value>) -> Result<Value, CoreError> {
    let cfg_err = |msg: &str| CoreError::typed("NativeConfigurationError", msg);
    let mut config = payload
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| cfg_err("native configuration must be an object"))?;
    let protocol_version = payload
        .get("protocol_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = payload
        .get("owner_user_id")
        .and_then(parse_exact_u64)
        .ok_or_else(|| cfg_err("native configuration owner differs from principal"))?;
    let frame_bytes = payload
        .get("frame_bytes")
        .and_then(parse_exact_u64)
        .unwrap_or(0);
    let handler_names: HashSet<String> = payload
        .get("handler_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let handlers_callable = payload
        .get("handlers_callable")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if config.get("owner_user_id").and_then(parse_exact_u64) != Some(owner) {
        return Err(cfg_err("native configuration owner differs from principal"));
    }
    if config.get("version").and_then(Value::as_str) != Some(protocol_version)
        || config.get("type").and_then(Value::as_str) != Some("configure")
    {
        return Err(cfg_err("native configuration protocol differs"));
    }
    let feedback = config
        .get("tool_feedback")
        .and_then(Value::as_str)
        .unwrap_or("text");
    if config.contains_key("tool_feedback") && !config["tool_feedback"].is_string()
        || !matches!(feedback, "text" | "multimodal")
    {
        return Err(cfg_err("native tool feedback mode invalid"));
    }
    let tools = config
        .get("tools")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| cfg_err("native read-tool catalog/callbacks differ"))?;
    let tool_keys: HashSet<String> = tools.keys().cloned().collect();
    let tools_valid = tool_keys == handler_names
        && handlers_callable
        && tools.values().all(|t| {
            t.as_object()
                .and_then(|o| o.get("permission"))
                .and_then(Value::as_str)
                .is_some_and(|p| matches!(p, "read" | "write" | "approval"))
        });
    if !tools_valid {
        return Err(cfg_err("native read-tool catalog/callbacks differ"));
    }
    let parallel_val = config.get("parallel_tool_names");
    if let Some(pv) = parallel_val {
        let Some(arr) = pv.as_array() else {
            return Err(cfg_err(
                "parallel tools must belong to the admitted read catalog",
            ));
        };
        let mut seen = HashSet::with_capacity(arr.len());
        for item in arr {
            let Some(name) = item.as_str().filter(|s| !s.is_empty()) else {
                return Err(cfg_err(
                    "parallel tools must belong to the admitted read catalog",
                ));
            };
            let is_read = tools
                .get(name)
                .and_then(Value::as_object)
                .and_then(|o| o.get("permission"))
                .and_then(Value::as_str)
                == Some("read");
            if !is_read || !seen.insert(name) {
                return Err(cfg_err(
                    "parallel tools must belong to the admitted read catalog",
                ));
            }
        }
    }
    let task_id = config
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| cfg_err("native task identity is required"))?
        .to_owned();
    if !handler_names.is_empty() {
        config.insert("tool_result_join".into(), Value::Bool(true));
    }

    let flag = |k: &str| payload.get(k).and_then(Value::as_bool).unwrap_or(false);

    // Approval policy
    let has_approval_policy = flag("has_approval_policy");
    let approval_decide_callable = flag("approval_decide_callable");
    let has_non_read = tools.values().any(|t| {
        t.as_object()
            .and_then(|o| o.get("permission"))
            .and_then(Value::as_str)
            != Some("read")
    });
    let approval_profile = config.get("approval_control");
    if !has_approval_policy && (approval_profile.is_some_and(|v| !v.is_null()) || has_non_read) {
        return Err(cfg_err("non-read tools require explicit approval policy"));
    }
    if has_approval_policy {
        let ok = approval_decide_callable
            && approval_profile
                .and_then(Value::as_object)
                .is_some_and(|p| {
                    p.get("receipts")
                        .and_then(parse_exact_u64)
                        .is_some_and(|n| n > 0)
                        && p.get("identity_bytes")
                            .and_then(parse_exact_u64)
                            .is_some_and(|n| n > 0)
                })
            && config
                .get("epoch")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
        if !ok {
            return Err(cfg_err("native approval composition is invalid"));
        }
    }

    // Text progress
    let has_on_text = flag("has_on_text");
    let on_text_callable = flag("on_text_callable");
    let mut text_limit: Option<u64> = None;
    if has_on_text {
        let out_bytes = config.get("output_bytes").and_then(parse_exact_u64);
        let rounds_present = config.contains_key("rounds");
        let rounds_val = config.get("rounds");
        let rounds_ok = match rounds_val {
            Some(Value::Null) => true,
            Some(v) => parse_exact_u64(v).is_some_and(|n| n > 0),
            None => false,
        };
        let rounds_u64 = rounds_val.and_then(parse_exact_u64);
        if !on_text_callable || out_bytes.is_none_or(|n| n == 0) || !rounds_present || !rounds_ok {
            return Err(cfg_err("native text requires bounded explicit consumer"));
        }
        config.insert("text_progress".into(), Value::Bool(true));
        if let Some(r) = rounds_u64 {
            text_limit = Some(out_bytes.unwrap().saturating_mul(r));
        }
    } else if config.get("text_progress") == Some(&Value::Bool(true)) {
        return Err(cfg_err("native text progress requires a consumer"));
    }

    // Round policy
    let has_round_policy = flag("has_round_policy");
    let round_reserve_settle_callable = flag("round_reserve_settle_callable");
    let round_prepare_callable = flag("round_prepare_callable");
    if has_round_policy {
        if !round_reserve_settle_callable {
            return Err(cfg_err("native round policy requires reserve and settle"));
        }
        if config.get("round_preparation") == Some(&Value::Bool(true)) && !round_prepare_callable {
            return Err(cfg_err("native preparation requires a prepare callback"));
        }
        config.insert(
            "round_preparation".into(),
            Value::Bool(round_prepare_callable),
        );
        if round_prepare_callable {
            if !config.contains_key("round_preparation_bytes") {
                config.insert(
                    "round_preparation_bytes".into(),
                    Value::Number(frame_bytes.into()),
                );
            }
            let sz = config
                .get("round_preparation_bytes")
                .and_then(parse_exact_u64);
            if sz.is_none_or(|n| n == 0 || n > frame_bytes) {
                return Err(cfg_err("native preparation frame bound invalid"));
            }
        }
        config.insert("round_control".into(), Value::Bool(true));
    } else if config.get("round_control") == Some(&Value::Bool(true))
        || config.get("round_preparation") == Some(&Value::Bool(true))
    {
        return Err(cfg_err("native round control requires an explicit policy"));
    }

    // Concurrent tool dispatch
    let concurrent_val = config
        .get("concurrent_tool_dispatch")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let Some(concurrent) = concurrent_val.as_bool() else {
        return Err(cfg_err(
            "concurrent native tools require round sibling control without read qualification",
        ));
    };
    if concurrent
        && (!has_round_policy
            || config.get("tool_sibling_control") != Some(&Value::Bool(true))
            || config.contains_key("parallel_tool_names"))
    {
        return Err(cfg_err(
            "concurrent native tools require round sibling control without read qualification",
        ));
    }

    // Progress policy
    let has_progress_policy = flag("has_progress_policy");
    let progress_valid = flag("progress_policy_valid");
    if has_progress_policy {
        if !has_round_policy || !progress_valid {
            return Err(cfg_err(
                "native progress requires explicit round and observation policies",
            ));
        }
        config.insert("progress_control".into(), Value::Bool(true));
        if let Some(npr) = payload.get("progress_no_progress_rounds") {
            config.insert("no_progress_rounds".into(), npr.clone());
        }
        if let Some(nfr) = payload.get("progress_nonretryable_failure_rounds") {
            config.insert("nonretryable_failure_rounds".into(), nfr.clone());
        }
    } else {
        let nonzero = ["no_progress_rounds", "nonretryable_failure_rounds"]
            .iter()
            .any(|k| config.get(*k).is_some_and(|v| v != &json!(0)));
        if config.get("progress_control") == Some(&Value::Bool(true)) || nonzero {
            return Err(cfg_err("native progress configuration requires a policy"));
        }
    }

    // Checkpoint policy
    let has_checkpoint_policy = flag("has_checkpoint_policy");
    let checkpoint_binding = payload.get("checkpoint_binding").and_then(Value::as_str);
    let checkpoint_core_callable = flag("checkpoint_core_callable");
    let checkpoint_pending_tools_val = payload.get("checkpoint_supports_pending_tools");
    let checkpoint_pending_callable = flag("checkpoint_pending_callable");
    if has_checkpoint_policy {
        if !has_round_policy
            || checkpoint_binding.is_none_or(str::is_empty)
            || !checkpoint_core_callable
        {
            return Err(cfg_err(
                "native checkpoint requires explicit round policy and binding",
            ));
        }
        config.insert("checkpoint_control".into(), Value::Bool(true));
        config.insert(
            "checkpoint_binding".into(),
            Value::String(checkpoint_binding.unwrap().to_owned()),
        );
        config.insert(
            "checkpoint_frame_bytes".into(),
            Value::Number(frame_bytes.into()),
        );
        let Some(pt) = checkpoint_pending_tools_val.and_then(Value::as_bool) else {
            return Err(cfg_err(
                "native pending tools require explicit capture and reconciliation",
            ));
        };
        if pt && !checkpoint_pending_callable {
            return Err(cfg_err(
                "native pending tools require explicit capture and reconciliation",
            ));
        }
        if config.get("checkpoint_pending_tools") == Some(&Value::Bool(true)) && !pt {
            return Err(cfg_err(
                "native pending tool configuration requires a policy",
            ));
        }
        if pt {
            config.insert("checkpoint_pending_tools".into(), Value::Bool(true));
        } else {
            config.shift_remove("checkpoint_pending_tools");
        }
    } else if config.get("checkpoint_control") == Some(&Value::Bool(true))
        || config
            .get("checkpoint_binding")
            .is_some_and(|v| !v.is_null())
        || config.get("checkpoint_pending_tools") == Some(&Value::Bool(true))
    {
        return Err(cfg_err("native checkpoint configuration requires a policy"));
    }

    // Model policy
    let has_model_policy = flag("has_model_policy");
    let model_core_callable = flag("model_core_callable");
    let round_accepts_cost = flag("round_accepts_native_cost");
    let model_has_pricing_hooks = flag("model_has_pricing_hooks");
    let mut pricing = false;
    let mut unbounded_ack = false;
    if has_model_policy {
        let mc = config.get("model_control").and_then(Value::as_object);
        let mctr = config.get("model_counter").and_then(Value::as_object);
        if !model_core_callable
            || mc.is_none()
            || mctr.is_none()
            || config.contains_key("token_admission")
        {
            return Err(cfg_err(
                "native model control requires one shared authority/counter and explicit recovery",
            ));
        }
        let mc = mc.unwrap();
        if !valid_ack_budget(mc) {
            return Err(cfg_err(
                "native model callback requires an explicit valid ACK budget",
            ));
        }
        unbounded_ack = mc.get("ack_ms").is_some_and(Value::is_null);
        let pricing_val = mc.get("pricing").cloned().unwrap_or(Value::Bool(false));
        let Some(p_bool) = pricing_val.as_bool() else {
            return Err(cfg_err("native pricing requires round settlement delivery"));
        };
        pricing = p_bool;
        if pricing && (!has_round_policy || !round_accepts_cost) {
            return Err(cfg_err("native pricing requires round settlement delivery"));
        }
        if !pricing && model_has_pricing_hooks {
            return Err(cfg_err(
                "native price resolver requires explicit pricing profile",
            ));
        }
    } else if config.contains_key("model_control") || config.contains_key("model_counter") {
        return Err(cfg_err("native model control requires a policy"));
    }

    // Wire tool preparation
    if let Some(wtp) = config.get("wire_tool_preparation") {
        if !wtp.is_boolean() {
            return Err(cfg_err(
                "native tools require exclusive prepared round history",
            ));
        }
        if wtp == &Value::Bool(true)
            && (config.get("round_preparation") != Some(&Value::Bool(true))
                || config.get("round_control") != Some(&Value::Bool(true))
                || config.contains_key("wire_tools"))
        {
            return Err(cfg_err(
                "native tools require exclusive prepared round history",
            ));
        }
    }

    // Shared / priced / tree / actor checkpoint flags
    let shared = config.get("checkpoint_shared_account") == Some(&Value::Bool(true));
    let model_ckpt_callable = flag("model_checkpoint_callable");
    let round_fee_ckpt_callable = flag("round_fee_checkpoint_callable");
    let mut counter_policy: Option<Value> = None;
    let mut ckpt_has_model = false;
    let mut ckpt_priced = false;
    let mut ckpt_tree_usage = false;
    let mut ckpt_actor_usage = false;

    if has_model_policy && has_checkpoint_policy {
        if !has_round_policy {
            return Err(cfg_err("shared checkpoint requires round control"));
        }
        let wire_model = config
            .get("template")
            .and_then(Value::as_object)
            .and_then(|t| t.get("model"))
            .and_then(Value::as_str);
        if !shared || !model_ckpt_callable || wire_model.is_none() {
            return Err(cfg_err(
                "shared checkpoint requires explicit account capture/recovery",
            ));
        }
        let mctr = config
            .get("model_counter")
            .and_then(Value::as_object)
            .unwrap();
        counter_policy = Some(json!({
            "encoding": mctr.get("encoding").cloned().unwrap_or(Value::Null),
            "output_field": mctr.get("output_field").cloned().unwrap_or(Value::Null),
            "wire_model": wire_model.unwrap(),
        }));
        ckpt_has_model = true;
        if pricing {
            if !round_fee_ckpt_callable {
                return Err(cfg_err(
                    "priced checkpoint requires explicit fee capture/recovery",
                ));
            }
            ckpt_priced = true;
            config.insert("checkpoint_fee_projection".into(), Value::Bool(true));
            config.insert("checkpoint_fee_executor_origins".into(), Value::Bool(true));
        }
    } else if shared {
        return Err(cfg_err("shared checkpoint flag requires both policies"));
    }

    if (config.get("checkpoint_fee_projection") == Some(&Value::Bool(true))
        || config.get("checkpoint_fee_executor_origins") == Some(&Value::Bool(true)))
        && !ckpt_priced
    {
        return Err(cfg_err(
            "native fee checkpoint flag requires priced shared checkpoint composition",
        ));
    }
    if config.get("checkpoint_tree_usage") == Some(&Value::Bool(true)) {
        if !ckpt_has_model {
            return Err(cfg_err(
                "tree checkpoint flag requires shared checkpoint composition",
            ));
        }
        ckpt_tree_usage = true;
    }
    if config.get("checkpoint_actor_account") == Some(&Value::Bool(true)) {
        if !ckpt_has_model || ckpt_tree_usage {
            return Err(cfg_err(
                "actor checkpoint requires exclusive shared-account scope",
            ));
        }
        ckpt_actor_usage = true;
        if ckpt_priced {
            config.insert("checkpoint_fee_payer_origins".into(), Value::Bool(true));
        }
    }
    if config.get("checkpoint_fee_payer_origins") == Some(&Value::Bool(true))
        && (!ckpt_priced || !ckpt_actor_usage)
    {
        return Err(cfg_err(
            "fee payer origins require priced actor checkpoint composition",
        ));
    }

    // Terminal persistence
    let has_terminal_policy = flag("has_terminal_policy");
    let terminal_persist_callable = flag("terminal_persist_callable");
    let checkpoint_seal_callable = flag("checkpoint_seal_callable");
    let term_profile = config.get("terminal_persistence").cloned();
    if !has_terminal_policy && term_profile.as_ref().is_some_and(|v| !v.is_null()) {
        return Err(cfg_err("native terminal persistence requires a policy"));
    }
    if has_terminal_policy {
        let valid = terminal_persist_callable
            && term_profile
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|p| {
                    p.get("operation_id")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        && p.get("attempts")
                            .and_then(parse_exact_u64)
                            .is_some_and(|n| n > 0)
                        && p.get("frame_bytes")
                            .and_then(parse_exact_u64)
                            .is_some_and(|n| n > 0 && n <= frame_bytes)
                        && valid_ack_budget(p)
                        && p.get("retry_reference").is_none_or(Value::is_boolean)
                        && p.get("completion_reference").is_none_or(Value::is_boolean)
                        && p.get("usage_summary").is_none_or(Value::is_boolean)
                });
        if !valid {
            return Err(cfg_err("native persistence profile/policy is invalid"));
        }
        if has_round_policy && has_checkpoint_policy {
            if !checkpoint_seal_callable {
                return Err(cfg_err(
                    "native durable checkpoint requires an explicit seal callback",
                ));
            }
            config.insert("checkpoint_terminal_fence".into(), Value::Bool(true));
        }
    }
    if config.get("checkpoint_terminal_fence") == Some(&Value::Bool(true))
        && !(has_terminal_policy && has_round_policy && has_checkpoint_policy)
    {
        return Err(cfg_err(
            "native checkpoint terminal fence requires both policies",
        ));
    }

    Ok(json!({
        "config": config,
        "task_id": task_id,
        "text_limit": text_limit,
        "concurrent": concurrent,
        "pricing": pricing,
        "unbounded_ack": unbounded_ack,
        "counter_policy": counter_policy,
        "ckpt_has_model": ckpt_has_model,
        "ckpt_priced": ckpt_priced,
        "ckpt_tree_usage": ckpt_tree_usage,
        "ckpt_actor_usage": ckpt_actor_usage,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_model_headers_and_pricing() {
        assert!(validate_model_dispatch_headers(&json!({"X-Custom": "abc"})).is_ok());
        assert!(validate_model_dispatch_headers(&json!({"Host": "evil"})).is_err());
        assert!(validate_model_dispatch_headers(&json!({"X-A": "a", "x-a": "b"})).is_err());

        let ok_price = json!({
            "input": 1.0,
            "output": 2.0,
            "cache_write_multiplier": 1.25,
            "cache_read_multiplier": 0.1,
            "margin": 0.0,
            "usd_to_cny": 7.2,
            "prompt_tokens": 100,
            "currency": "USD"
        });
        assert!(validate_model_pricing(&ok_price).is_ok());
    }

    #[test]
    fn validates_usage_summary_and_model_content() {
        let ok = json!({
            "profile": "tofu.additive-usage/u64-f64-v1",
            "counts": {
                "prompt_tokens": 10,
                "prompt_tokens_details": {"cached_tokens": 5}
            }
        });
        assert!(validate_usage_summary(&ok).is_ok());

        let bad_priv = json!({
            "profile": "tofu.additive-usage/u64-f64-v1",
            "counts": {"_secret": 1}
        });
        assert!(validate_usage_summary(&bad_priv).is_err());

        assert!(validate_model_content(&json!([{"type": "text", "text": "hi"}])).is_ok());
        assert!(validate_model_content(&json!([])).is_err());
    }
}
