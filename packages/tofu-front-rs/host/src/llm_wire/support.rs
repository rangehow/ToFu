//! Shared error, JSON formatting, reasoning control, and route-feature helpers
//! for `llm_wire`.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

pub const INVALID_ENCRYPTED_CONTENT_CODE: &str = "invalid_encrypted_content";

const RANKED_DEPTHS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Clone, Debug)]
pub struct WireError {
    pub error_type: String,
    pub message: String,
    pub code: Option<String>,
}

impl WireError {
    pub fn value_error(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError".to_owned(),
            message: msg.into(),
            code: None,
        }
    }

    pub fn coded(
        error_type: impl Into<String>,
        code: impl Into<String>,
        msg: impl Into<String>,
    ) -> Self {
        Self {
            error_type: error_type.into(),
            message: msg.into(),
            code: Some(code.into()),
        }
    }
}

/// Format JSON with Python's default `json.dumps(..., ensure_ascii=False)` spacing (`", "`, `": "`).
pub fn dumps_py_default(value: &Value) -> String {
    let mut out = String::new();
    write_py_default(&mut out, value);
    out
}

fn write_py_default(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(_) => {
            if let Ok(encoded) = serde_json::to_string(value) {
                out.push_str(&encoded);
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_default(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if let Ok(ek) = serde_json::to_string(k) {
                    out.push_str(&ek);
                }
                out.push_str(": ");
                write_py_default(out, v);
            }
            out.push('}');
        }
    }
}

fn conv_err(code: &str) -> WireError {
    WireError::coded(
        "ProtocolConversionError",
        code,
        format!("protocol_conversion:{code}"),
    )
}

fn check_finite_json(value: &Value) -> Result<(), WireError> {
    match value {
        Value::Number(n) => {
            if n.as_i64().is_none()
                && n.as_u64().is_none()
                && !n.as_f64().is_some_and(f64::is_finite)
            {
                return Err(conv_err("tool_arguments_invalid_json"));
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr {
                check_finite_json(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for v in map.values() {
                check_finite_json(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn object_arguments(value: &Value) -> Result<Value, WireError> {
    match value {
        Value::String(s) => {
            let parsed: Value =
                serde_json::from_str(s).map_err(|_| conv_err("tool_arguments_invalid_json"))?;
            if !parsed.is_object() {
                return Err(conv_err("tool_arguments_object_required"));
            }
            check_finite_json(&parsed)?;
            Ok(parsed)
        }
        Value::Object(_) => {
            check_finite_json(value)?;
            Ok(value.clone())
        }
        _ => Err(conv_err("tool_arguments_object_required")),
    }
}

fn contract_err(kind: &str, details: &str) -> WireError {
    let k: String = kind.chars().take(64).collect();
    let d: String = details.chars().take(160).collect();
    WireError::coded("ReasoningContractError", k.clone(), format!("{k}: {d}"))
}

fn ranked_index(depth: &str) -> Option<usize> {
    RANKED_DEPTHS.iter().position(|&d| d == depth)
}

pub fn native_reasoning_effort(body: &Map<String, Value>) -> Result<Option<String>, WireError> {
    let mut values: Vec<Value> = Vec::new();
    for key in ["effort", "reasoning_effort"] {
        if let Some(v) = body.get(key) {
            if !v.is_null() {
                values.push(v.clone());
            }
        }
    }
    for key in ["reasoning", "output_config"] {
        if let Some(sec) = body.get(key).and_then(Value::as_object) {
            if let Some(v) = sec.get("effort") {
                if !v.is_null() {
                    values.push(v.clone());
                }
            }
        }
    }
    for v in &values {
        match v.as_str() {
            Some(s) if !s.is_empty() && s.chars().count() <= 64 => {}
            _ => {
                return Err(contract_err(
                    "invalid_intent",
                    "reasoning effort is invalid",
                ))
            }
        }
    }
    if let Some(first) = values.first().and_then(Value::as_str) {
        if values.iter().skip(1).any(|v| v.as_str() != Some(first)) {
            return Err(contract_err(
                "reasoning_effort_conflict",
                "native efforts disagree",
            ));
        }
        return Ok(Some(first.to_owned()));
    }
    Ok(None)
}

fn canonical_ordering(efforts: &[String], reasoning: &Map<String, Value>) -> Vec<String> {
    let disabled = reasoning.get("disabled_effort").and_then(Value::as_str);
    let selectable: Vec<&String> = efforts
        .iter()
        .filter(|e| e.as_str() != "none" && Some(e.as_str()) != disabled)
        .collect();
    let mut known: Vec<&String> = selectable
        .iter()
        .copied()
        .filter(|e| ranked_index(e).is_some())
        .collect();
    known.sort_by_key(|e| ranked_index(e).unwrap_or(usize::MAX));
    let unknown: Vec<&String> = selectable
        .iter()
        .copied()
        .filter(|e| ranked_index(e).is_none())
        .collect();
    let mut out = Vec::with_capacity(selectable.len());
    let (mut ki, mut ui) = (0usize, 0usize);
    for e in selectable {
        if ranked_index(e).is_some() {
            out.push(known[ki].clone());
            ki += 1;
        } else {
            out.push(unknown[ui].clone());
            ui += 1;
        }
    }
    out
}

fn cheapest_rung(efforts: &[String], reasoning: &Map<String, Value>) -> Option<String> {
    canonical_ordering(efforts, reasoning).into_iter().next()
}

fn clamp_preset(
    value: &str,
    efforts: &[String],
    reasoning: &Map<String, Value>,
) -> (Option<String>, bool) {
    let mapped = if efforts.iter().any(|e| e == value) {
        value.to_owned()
    } else {
        reasoning
            .get("effort_map")
            .and_then(Value::as_object)
            .and_then(|m| m.get(value))
            .and_then(Value::as_str)
            .unwrap_or(value)
            .to_owned()
    };
    if efforts.iter().any(|e| e == &mapped) {
        let clamped = mapped != value;
        return (Some(mapped), clamped);
    }
    let order = canonical_ordering(efforts, reasoning);
    if let Some(target_rank) = ranked_index(value) {
        let below: Vec<&String> = order
            .iter()
            .filter(|e| ranked_index(e).is_some_and(|r| r <= target_rank))
            .collect();
        if let Some(last) = below.last() {
            return (Some((*last).clone()), true);
        }
    }
    if let Some(default) = reasoning.get("default_effort").and_then(Value::as_str) {
        if efforts.iter().any(|e| e == default) {
            return (Some(default.to_owned()), true);
        }
    }
    (order.into_iter().next(), true)
}

pub fn resolve_reasoning_control(
    reasoning: &Map<String, Value>,
    mode_in: &str,
    value: Option<&str>,
    plugin_registered: bool,
) -> Result<(String, bool, Option<String>, String), WireError> {
    let fmt = reasoning
        .get("wire_format")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let support = reasoning
        .get("support")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut mode = mode_in.to_owned();
    let mut enabled = !matches!(mode.as_str(), "off" | "default");

    if mode == "default" {
        if support == "supported" && fmt == "reasoning_effort" {
            if let Some(default) = reasoning.get("default_effort").and_then(Value::as_str) {
                return Ok((
                    fmt.to_owned(),
                    true,
                    Some(default.to_owned()),
                    "default".to_owned(),
                ));
            }
        }
        return Ok((fmt.to_owned(), false, None, "default".to_owned()));
    }
    if support != "supported" {
        if mode == "off" && support == "unsupported" {
            return Ok(("none".to_owned(), false, None, "off".to_owned()));
        }
        return Err(contract_err(
            "unsupported_reasoning",
            "destination reasoning support is not declared",
        ));
    }
    if reasoning.get("effort_knowledge").and_then(Value::as_str) == Some("undocumented") {
        if mode == "exact" {
            return Err(contract_err(
                "unsupported_effort",
                "destination effort ladder is undocumented",
            ));
        }
        return Ok((fmt.to_owned(), false, None, "default".to_owned()));
    }
    let cannot_disable = reasoning.get("can_disable").and_then(Value::as_bool) != Some(true);
    if mode == "off" && cannot_disable {
        mode = "lowest".to_owned();
        enabled = true;
    }
    if fmt == "none" {
        return Err(contract_err(
            "unrepresentable_reasoning",
            "destination has no reasoning control",
        ));
    }
    if !matches!(
        fmt,
        "thinking_type"
            | "reasoning_effort"
            | "enable_thinking"
            | "chat_template_kwargs"
            | "reasoning_split"
    ) && !plugin_registered
    {
        return Err(contract_err(
            "unknown_dialect",
            "destination dialect is not registered",
        ));
    }

    let efforts: Vec<String> = reasoning
        .get("supported_efforts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let resolved: Option<String> = match mode.as_str() {
        "exact" => {
            let Some(v) = value else {
                return Err(contract_err(
                    "unsupported_effort",
                    "exact effort cannot be represented",
                ));
            };
            if !efforts.iter().any(|e| e == v) {
                return Err(contract_err(
                    "unsupported_effort",
                    "exact effort cannot be represented",
                ));
            }
            Some(v.to_owned())
        }
        "preset" => clamp_preset(value.unwrap_or(""), &efforts, reasoning).0,
        "lowest" => cheapest_rung(&efforts, reasoning),
        "enabled" => reasoning
            .get("default_effort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| cheapest_rung(&efforts, reasoning)),
        "off" => reasoning
            .get("disabled_effort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                if efforts.iter().any(|e| e == "none") {
                    Some("none".to_owned())
                } else {
                    None
                }
            }),
        _ => None,
    };

    if let Some(ref res) = resolved {
        if !efforts.iter().any(|e| e == res) {
            return Err(contract_err(
                "unsupported_effort",
                "requested effort is not in destination ladder",
            ));
        }
        let disabled = reasoning.get("disabled_effort").and_then(Value::as_str);
        if enabled && (res == "none" || Some(res.as_str()) == disabled) {
            return Err(contract_err(
                "unsupported_effort",
                "an enabled request resolved to a disabled effort",
            ));
        }
    }
    if fmt == "reasoning_effort" && resolved.is_none() {
        return Err(contract_err(
            "unrepresentable_reasoning",
            "destination has no effort for this intent",
        ));
    }
    Ok((fmt.to_owned(), enabled, resolved, mode))
}

fn feature_protocol(feature: &str) -> Option<&'static str> {
    match feature {
        "chat_cache_breakpoints" => Some("openai"),
        "responses_programmatic"
        | "responses_multi_agent"
        | "responses_compaction"
        | "responses_websocket"
        | "responses_custom_tool"
        | "responses_allowed_tools"
        | "responses_prompt_cache"
        | "responses_cache_breakpoints"
        | "responses_safety_identifier"
        | "responses_reasoning_replay"
        | "responses_reasoning_summary"
        | "responses_reasoning_mode"
        | "responses_text_verbosity"
        | "responses_image_detail" => Some("responses"),
        "anthropic_compaction" => Some("anthropic"),
        _ => None,
    }
}

fn is_gateway_feature(feature: &str) -> bool {
    matches!(
        feature,
        "cache_affinity_mt_session_id" | "cache_affinity_opencode_session"
    )
}

fn is_codex_dialect_feature(feature: &str) -> bool {
    matches!(
        feature,
        "responses_reasoning_replay" | "responses_prompt_cache" | "responses_reasoning_summary"
    )
}

pub fn route_feature(
    profile: Option<&Value>,
    feature: &str,
    protocol: &str,
    oauth: &str,
) -> Option<bool> {
    let profile_val = profile?;
    if profile_val.is_null() {
        return None;
    }
    let Some(map) = profile_val.as_object() else {
        return Some(false);
    };
    let wire = if protocol == "openai_responses" {
        "responses"
    } else {
        protocol
    };
    if !is_gateway_feature(feature) && feature_protocol(feature) != Some(wire) {
        return Some(false);
    }
    if !oauth.is_empty() && !is_codex_dialect_feature(feature) {
        return Some(false);
    }
    if let Some(features) = map.get("features").and_then(Value::as_object) {
        if let Some(val) = features.get(feature) {
            return Some(val.as_str() == Some("supported"));
        }
    }
    Some(oauth == "codex" && is_codex_dialect_feature(feature))
}

struct EncryptedRegexes {
    input_param: Regex,
    invalid_encrypted_msg: Regex,
}

fn encrypted_regexes() -> &'static EncryptedRegexes {
    static RE: OnceLock<EncryptedRegexes> = OnceLock::new();
    RE.get_or_init(|| EncryptedRegexes {
        input_param: Regex::new(
            r"^input(?:(?:\[([0-9]{1,10})\]|\.([0-9]{1,10})))?(\.encrypted_content)?$",
        )
        .expect("static regex"),
        invalid_encrypted_msg: Regex::new(
            r"^The encrypted content for item [A-Za-z0-9_-]{1,256} could not be verified\.",
        )
        .expect("static regex"),
    })
}

pub fn normalize_invalid_encrypted_param(param: Option<&str>) -> Option<String> {
    let raw = param?;
    let caps = encrypted_regexes().input_param.captures(raw)?;
    let idx = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str());
    let suffix = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let mut out = String::from("input");
    if let Some(i_str) = idx {
        if let Ok(n) = i_str.parse::<u64>() {
            out.push('[');
            out.push_str(&n.to_string());
            out.push(']');
        }
    }
    out.push_str(suffix);
    Some(out)
}

pub fn invalid_encrypted_content_error_object(error: &Value) -> bool {
    let Some(obj) = error.as_object() else {
        return false;
    };
    if obj.get("code").and_then(Value::as_str) == Some(INVALID_ENCRYPTED_CONTENT_CODE) {
        return true;
    }
    let code_truthy = match obj.get("code") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    };
    if code_truthy {
        return false;
    }
    obj.get("message")
        .and_then(Value::as_str)
        .is_some_and(|msg| encrypted_regexes().invalid_encrypted_msg.is_match(msg))
}
