//! Pure-Rust reasoning intent capture, validation, effort-ladder clamping,
//! control resolution, and wire compilation (`lib/llm/reasoning.py`).

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::rpc::RpcError;

pub const SAMPLING_KEYS: &[&str] = &[
    "temperature",
    "top_p",
    "top_k",
    "presence_penalty",
    "frequency_penalty",
    "stop",
];
pub const WIRE_KEYS: &[&str] = &[
    "thinking",
    "enable_thinking",
    "reasoning_split",
    "reasoning_effort",
    "effort",
];
const RESTORABLE_DEPTHS: &[&str] = &[
    "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "lowest", "enabled", "none",
];
const RANKED_DEPTHS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

fn contract_err(kind: &str, details: &str) -> RpcError {
    let k: String = kind.chars().take(64).collect();
    let d: String = details.chars().take(160).collect();
    RpcError::coded("ReasoningContractError", k.clone(), format!("{k}: {d}"))
}

fn ranked_index(depth: &str) -> Option<usize> {
    RANKED_DEPTHS.iter().position(|&d| d == depth)
}

pub fn native_reasoning_effort(body: &Map<String, Value>) -> Result<Option<String>, RpcError> {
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

pub fn native_intent(body: &Map<String, Value>) -> Result<Map<String, Value>, RpcError> {
    let mut sections: Map<String, Value> = Map::new();
    for key in [
        "thinking",
        "chat_template_kwargs",
        "reasoning",
        "output_config",
    ] {
        match body.get(key) {
            None | Some(Value::Null) => {
                sections.insert(key.to_owned(), Value::Object(Map::new()));
            }
            Some(Value::Object(m)) => {
                sections.insert(key.to_owned(), Value::Object(m.clone()));
            }
            _ => {
                return Err(contract_err(
                    "invalid_intent",
                    "native reasoning fields must be objects",
                ));
            }
        }
    }
    let effort = native_reasoning_effort(body)?;
    let thinking = sections["thinking"].as_object().unwrap();
    let template = sections["chat_template_kwargs"].as_object().unwrap();

    let mut enabled: Option<Value> = body
        .get("enable_thinking")
        .cloned()
        .or_else(|| template.get("enable_thinking").cloned());
    if let Some(tt) = thinking.get("type").and_then(Value::as_str) {
        if matches!(tt, "enabled" | "adaptive" | "disabled") {
            enabled = Some(Value::Bool(tt != "disabled"));
        }
    }

    let enabled_false = enabled == Some(Value::Bool(false));
    let enabled_true = enabled == Some(Value::Bool(true));
    let reasoning_split_truthy = match body.get("reasoning_split") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    };

    let (mut mode, value): (&str, Option<String>) =
        if effort.as_deref() == Some("none") || enabled_false {
            ("off", None)
        } else if let Some(eff) = effort {
            ("exact", Some(eff))
        } else if enabled_true || reasoning_split_truthy {
            ("enabled", None)
        } else {
            ("default", None)
        };

    let budget_val = thinking.get("budget_tokens");
    let mut budget_int: Option<i64> = None;
    if let Some(bv) = budget_val {
        if !bv.is_null() {
            if bv.is_boolean() {
                return Err(contract_err(
                    "invalid_intent",
                    "reasoning budget is invalid",
                ));
            }
            match bv.as_i64() {
                Some(n) if (1..=1_000_000).contains(&n) => {
                    budget_int = Some(n);
                }
                _ => {
                    return Err(contract_err(
                        "invalid_intent",
                        "reasoning budget is invalid",
                    ))
                }
            }
        }
    }
    if budget_int.is_some() && mode == "default" {
        mode = "enabled";
    }

    let mut sampling = Map::new();
    for &k in SAMPLING_KEYS {
        if let Some(v) = body.get(k) {
            sampling.insert(k.to_owned(), v.clone());
        }
    }

    let mut out = Map::new();
    out.insert("version".into(), json!(1));
    out.insert("mode".into(), Value::String(mode.to_owned()));
    out.insert(
        "value".into(),
        value.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert("strict".into(), Value::Bool(mode != "default"));
    out.insert("sampling".into(), Value::Object(sampling));
    out.insert("source".into(), Value::String("native".to_owned()));
    if let Some(b) = budget_int {
        out.insert("budget_tokens".into(), json!(b));
    }
    Ok(out)
}

pub fn capture_intent(
    thinking_enabled: Option<&Value>,
    thinking_depth: Option<&Value>,
    effort: Option<&Value>,
    preset: Option<&Value>,
    temperature: &Value,
    extra: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, RpcError> {
    let empty = Map::new();
    let extra = extra.unwrap_or(&empty);

    for v in [thinking_depth, effort, preset].into_iter().flatten() {
        if !v.is_null() {
            match v.as_str() {
                Some(s) if s.chars().count() <= 64 => {}
                _ => {
                    return Err(contract_err(
                        "invalid_intent",
                        "reasoning choice is invalid",
                    ));
                }
            }
        }
    }
    let te_bool: Option<bool> = match thinking_enabled {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(contract_err(
                "invalid_intent",
                "reasoning enablement must be boolean",
            ));
        }
    };
    let td_str = thinking_depth.and_then(Value::as_str);
    let eff_str = effort.and_then(Value::as_str);
    let preset_str = preset.and_then(Value::as_str).unwrap_or("medium");

    let mut mode = "default";
    let mut value: Option<String> = None;
    let mut strict = false;

    if te_bool == Some(false) && !matches!(td_str, Some("off" | "default") | None) {
        mode = "off";
        value = None;
        strict = true;
    } else if let Some(td) = td_str {
        mode = if matches!(td, "off" | "default" | "lowest" | "enabled") {
            td
        } else {
            "preset"
        };
        value = Some(td.to_owned());
        strict = true;
    } else if let Some(eff) = eff_str {
        mode = if eff == "none" {
            "off"
        } else if matches!(eff, "off" | "default" | "lowest" | "enabled") {
            eff
        } else {
            "exact"
        };
        value = Some(eff.to_owned());
        strict = true;
    } else if let Some(te) = te_bool {
        if te {
            mode = "preset";
            value = Some(preset_str.to_owned());
        } else {
            mode = "off";
            value = None;
        }
    } else if WIRE_KEYS.iter().any(|k| extra.contains_key(*k))
        || ["chat_template_kwargs", "reasoning", "output_config"]
            .iter()
            .any(|k| extra.contains_key(*k))
    {
        let mut merged = extra.clone();
        if !merged.contains_key("temperature") {
            merged.insert("temperature".into(), temperature.clone());
        }
        return native_intent(&merged);
    }

    let mut sampling = Map::new();
    sampling.insert("temperature".into(), temperature.clone());
    for &k in SAMPLING_KEYS {
        if let Some(v) = extra.get(k) {
            sampling.insert(k.to_owned(), v.clone());
        }
    }

    let mut out = Map::new();
    out.insert("version".into(), json!(1));
    out.insert("mode".into(), Value::String(mode.to_owned()));
    out.insert(
        "value".into(),
        value.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert("strict".into(), Value::Bool(strict));
    out.insert("sampling".into(), Value::Object(sampling));
    out.insert("source".into(), Value::String("product".to_owned()));
    Ok(out)
}

pub fn validate_intent(intent: &Value) -> Result<(), RpcError> {
    let Some(map) = intent.as_object() else {
        return Err(contract_err(
            "invalid_intent",
            "reasoning intent is invalid",
        ));
    };
    let ver_ok = match map.get("version") {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    };
    let mode = map.get("mode").and_then(Value::as_str);
    let mode_ok = matches!(
        mode,
        Some("default" | "off" | "lowest" | "enabled" | "preset" | "exact")
    );
    let sampling_ok = matches!(map.get("sampling"), None | Some(Value::Object(_)));
    let strict_ok = map.get("strict").is_some_and(Value::is_boolean);
    if !(ver_ok && mode_ok && sampling_ok && strict_ok) {
        return Err(contract_err(
            "invalid_intent",
            "reasoning intent is invalid",
        ));
    }
    const ALLOWED_INTENT: &[&str] = &[
        "version",
        "mode",
        "value",
        "strict",
        "sampling",
        "source",
        "budget_tokens",
    ];
    if map.keys().any(|k| !ALLOWED_INTENT.contains(&k.as_str())) {
        return Err(contract_err(
            "invalid_intent",
            "unknown reasoning intent fields",
        ));
    }
    let val = map.get("value");
    let val_is_none = matches!(val, None | Some(Value::Null));
    if !val_is_none {
        match val.and_then(Value::as_str) {
            Some(s) if !s.is_empty() && s.chars().count() <= 64 => {}
            _ => {
                return Err(contract_err(
                    "invalid_intent",
                    "reasoning effort is invalid",
                ));
            }
        }
    }
    if matches!(mode, Some("exact" | "preset")) && val_is_none {
        return Err(contract_err(
            "invalid_intent",
            "reasoning effort is required",
        ));
    }
    let source = match map.get("source") {
        None => Some("native"),
        Some(v) => v.as_str(),
    };
    if !matches!(source, Some("native" | "product")) {
        return Err(contract_err(
            "invalid_intent",
            "reasoning source is invalid",
        ));
    }
    if let Some(sampling) = map.get("sampling").and_then(Value::as_object) {
        for (k, v) in sampling {
            if !SAMPLING_KEYS.contains(&k.as_str()) {
                return Err(contract_err("invalid_intent", "unknown sampling fields"));
            }
            if v.is_null() {
                continue;
            }
            if k == "stop" {
                let items: Vec<&Value> = match v {
                    Value::String(_) => vec![v],
                    Value::Array(arr) => arr.iter().collect(),
                    _ => {
                        return Err(contract_err("invalid_intent", "stop sequences are invalid"));
                    }
                };
                if items.len() > 64
                    || items
                        .iter()
                        .any(|i| i.as_str().is_none_or(|s| s.chars().count() > 8192))
                {
                    return Err(contract_err("invalid_intent", "stop sequences are invalid"));
                }
            } else {
                let ok = match v {
                    Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
                    _ => false,
                };
                if !ok {
                    return Err(contract_err(
                        "invalid_intent",
                        "sampling values must be finite numbers",
                    ));
                }
            }
        }
    }
    if let Some(bv) = map.get("budget_tokens") {
        if !bv.is_null() {
            let ok = match bv {
                Value::Number(n) => n.as_i64().is_some_and(|x| (1..=1_000_000).contains(&x)),
                _ => false,
            };
            if !ok {
                return Err(contract_err(
                    "invalid_intent",
                    "reasoning budget is invalid",
                ));
            }
        }
    }
    Ok(())
}

pub fn clear_reasoning_fields(body: &mut Map<String, Value>) {
    for &k in WIRE_KEYS {
        body.remove(k);
    }
    for &k in SAMPLING_KEYS {
        body.remove(k);
    }
    for key in ["reasoning", "output_config"] {
        if let Some(sec) = body.get(key).and_then(Value::as_object) {
            if sec.contains_key("effort") {
                let mut next = sec.clone();
                next.remove("effort");
                if next.is_empty() {
                    body.remove(key);
                } else {
                    body.insert(key.to_owned(), Value::Object(next));
                }
            }
        }
    }
    if let Some(kw) = body.get("chat_template_kwargs").and_then(Value::as_object) {
        let mut next = kw.clone();
        for k in ["enable_thinking", "thinking", "reasoning_effort", "effort"] {
            next.remove(k);
        }
        if next.is_empty() {
            body.remove("chat_template_kwargs");
        } else {
            body.insert("chat_template_kwargs".into(), Value::Object(next));
        }
    }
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
) -> Result<(String, bool, Option<String>, String), RpcError> {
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

pub fn clamp_reasoning_depth(selectable: &[String], depth: &str) -> String {
    if depth == "default" || selectable.iter().any(|s| s == depth) {
        return depth.to_owned();
    }
    let rungs: Vec<&String> = selectable
        .iter()
        .filter(|d| !matches!(d.as_str(), "default" | "off" | "lowest"))
        .collect();
    if matches!(depth, "off" | "lowest" | "none") {
        if depth == "none" && selectable.iter().any(|s| s == "off") {
            return "off".to_owned();
        }
        return rungs
            .first()
            .map(|s| (*s).clone())
            .unwrap_or_else(|| "default".to_owned());
    }
    let Some(target) = ranked_index(depth) else {
        return "default".to_owned();
    };
    let mut best: Option<(usize, &String)> = None;
    for d in rungs {
        if let Some(r) = ranked_index(d) {
            if r <= target && best.is_none_or(|(br, _)| r > br) {
                best = Some((r, d));
            }
        }
    }
    best.map(|(_, s)| s.clone())
        .unwrap_or_else(|| "default".to_owned())
}

pub fn reasoning_depth_restoration(selectable: &[String]) -> Value {
    let mut replacements = Map::new();
    for &depth in RESTORABLE_DEPTHS {
        if !selectable.iter().any(|s| s == depth) {
            replacements.insert(
                depth.to_owned(),
                Value::String(clamp_reasoning_depth(selectable, depth)),
            );
        }
    }
    json!({
        "fallback": "default",
        "replacements": replacements,
    })
}

pub fn apply_sampling(body: &mut Map<String, Value>, sampling: &Map<String, Value>, mode: &str) {
    let enabled = !matches!(mode, "off" | "default");
    let key = if enabled {
        "enabled_temperature"
    } else {
        "disabled_temperature"
    };
    let mut temp = if mode != "default" {
        sampling.get(key)
    } else {
        None
    };
    if temp.is_none() || temp == Some(&Value::Null) {
        temp = sampling.get("temperature");
    }
    match temp {
        Some(Value::String(s)) if s == "omit" => {
            body.remove("temperature");
        }
        Some(Value::String(s)) if s == "allow" => {}
        Some(Value::Null) | None => {}
        Some(v) => {
            body.insert("temperature".into(), v.clone());
        }
    }
    if let Some(cur) = body.get("temperature").and_then(Value::as_f64) {
        let mut t = cur;
        let mut changed = false;
        if let Some(min_t) = sampling.get("min_temperature").and_then(Value::as_f64) {
            if min_t > t {
                t = min_t;
                changed = true;
            }
        }
        if let Some(max_t) = sampling.get("max_temperature").and_then(Value::as_f64) {
            if max_t < t {
                t = max_t;
                changed = true;
            }
        }
        if changed {
            if let Some(n) = serde_json::Number::from_f64(t) {
                body.insert("temperature".into(), Value::Number(n));
            }
        }
    }
    let mut omit: BTreeSet<String> = BTreeSet::new();
    for field in ["omit_params", "omit"] {
        if let Some(arr) = sampling.get(field).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    omit.insert(s.to_owned());
                }
            }
        }
    }
    for k in omit {
        body.remove(&k);
    }
}

pub fn defer_reasoning_compilation(
    body: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let mut working = body.clone();
    let intent_val = match working.get("_reasoning_intent") {
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::Object(native_intent(&working)?),
    };
    validate_intent(&intent_val)?;
    working.insert("_reasoning_intent".into(), intent_val.clone());
    clear_reasoning_fields(&mut working);
    if let Some(sampling) = intent_val.get("sampling").and_then(Value::as_object) {
        for (k, v) in sampling {
            working.insert(k.clone(), v.clone());
        }
    }
    for k in [
        "_route_inference_profile",
        "_inference_profile",
        "_reasoning_resolution",
    ] {
        working.remove(k);
    }
    working.insert("_reasoning_pending".into(), Value::Bool(true));
    Ok(working)
}

/// Compile a configured profile (built-in wire formats) onto `body`.
/// Returns `Ok(compiled_body)` or `Err(RpcError)` if contract violated.
pub fn compile_configured_reasoning(
    body_in: &Map<String, Value>,
    inference_profile: &Map<String, Value>,
) -> Result<Map<String, Value>, RpcError> {
    let mut body = body_in.clone();
    if !body.contains_key("_reasoning_intent") {
        let ni = native_intent(&body)?;
        body.insert("_reasoning_intent".into(), Value::Object(ni));
    }
    let intent_val = body
        .get("_reasoning_intent")
        .cloned()
        .unwrap_or(Value::Null);
    validate_intent(&intent_val)?;
    let intent = intent_val.as_object().unwrap();

    let requested = intent
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    let value = intent
        .get("value")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let strict = intent
        .get("strict")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    clear_reasoning_fields(&mut body);
    if let Some(sampling) = intent.get("sampling").and_then(Value::as_object) {
        for (k, v) in sampling {
            body.insert(k.clone(), v.clone());
        }
    }

    let empty = Map::new();
    let r = inference_profile
        .get("reasoning")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let support = r
        .get("support")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    let mut mode = requested.clone();
    let mut effective = requested.clone();
    let mut reason = "matched".to_owned();

    if mode == "off" && !strict && support == "unknown" {
        mode = "default".to_owned();
        effective = "default".to_owned();
        reason = "disable_not_verified".to_owned();
    }

    let (fmt, enabled, resolved, next_mode) =
        resolve_reasoning_control(r, &mode, value.as_deref(), false)?;
    mode = next_mode;

    if requested != "default"
        && mode == "default"
        && r.get("effort_knowledge").and_then(Value::as_str) == Some("undocumented")
    {
        effective = "default".to_owned();
        reason = "effort_undocumented_fell_back_to_default".to_owned();
    }
    if requested == "off" && enabled && reason == "matched" {
        effective = "lowest".to_owned();
        reason = "disable_unavailable_fell_back_to_lowest".to_owned();
    } else if requested == "preset" && value.is_some() && resolved != value && reason == "matched" {
        effective = "preset".to_owned();
        reason = "preset_clamped_to_representable".to_owned();
    }

    if mode != "default" && support != "unsupported" {
        if fmt == "thinking_type" {
            let enabled_type = r
                .get("enabled_type")
                .and_then(Value::as_str)
                .unwrap_or("enabled");
            let mut thinking = Map::new();
            thinking.insert(
                "type".into(),
                Value::String(if enabled { enabled_type } else { "disabled" }.to_owned()),
            );
            if enabled {
                if let Some(extra) = r.get("thinking_extra").and_then(Value::as_object) {
                    for (k, v) in extra {
                        thinking.insert(k.clone(), v.clone());
                    }
                }
                thinking.insert("type".into(), Value::String(enabled_type.to_owned()));
                if let Some(disp) = r.get("display").and_then(Value::as_str) {
                    if !disp.is_empty() {
                        thinking.insert("display".into(), Value::String(disp.to_owned()));
                    }
                }
                match r.get("preserve_history").and_then(Value::as_str) {
                    Some("keep_all") => {
                        thinking.insert("keep".into(), Value::String("all".to_owned()));
                    }
                    Some("clear_thinking_false") => {
                        let has_rc =
                            body.get("messages")
                                .and_then(Value::as_array)
                                .is_some_and(|msgs| {
                                    msgs.iter().any(|m| {
                                        m.as_object()
                                            .and_then(|o| o.get("reasoning_content"))
                                            .and_then(Value::as_str)
                                            .is_some_and(|s| !s.is_empty())
                                    })
                                });
                        if has_rc {
                            thinking.insert("clear_thinking".into(), Value::Bool(false));
                        }
                    }
                    _ => {}
                }
                if let Some(budget) = r.get("default_budget_tokens").and_then(Value::as_i64) {
                    let min_b = r
                        .get("min_budget_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let max_b = r
                        .get("max_budget_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(budget);
                    let clamped = budget.min(max_b).max(min_b);
                    thinking.insert("budget_tokens".into(), json!(clamped));
                }
            }
            body.insert("thinking".into(), Value::Object(thinking));
        } else if fmt == "enable_thinking" || fmt == "reasoning_split" {
            body.insert(fmt.clone(), Value::Bool(enabled));
        } else if fmt == "chat_template_kwargs" {
            let mut kw = body
                .get("chat_template_kwargs")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            kw.insert("enable_thinking".into(), Value::Bool(enabled));
            body.insert("chat_template_kwargs".into(), Value::Object(kw));
        } else if fmt != "none" && fmt != "reasoning_effort" {
            return Err(contract_err(
                "unknown_dialect",
                "destination dialect is not registered",
            ));
        }
        if let Some(ref res) = resolved {
            if enabled || fmt == "reasoning_effort" {
                let effort_field = r
                    .get("effort_field")
                    .and_then(Value::as_str)
                    .unwrap_or("reasoning_effort");
                body.insert(effort_field.to_owned(), Value::String(res.clone()));
            }
        }
        if fmt == "none" && mode != "default" {
            return Err(contract_err(
                "unrepresentable_reasoning",
                "destination has no reasoning control",
            ));
        }
    }
    if mode == "default" && fmt == "reasoning_effort" {
        if let Some(ref res) = resolved {
            let effort_field = r
                .get("effort_field")
                .and_then(Value::as_str)
                .unwrap_or("reasoning_effort");
            body.insert(effort_field.to_owned(), Value::String(res.clone()));
        }
    }

    let sampling_cfg = inference_profile
        .get("sampling")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    apply_sampling(&mut body, sampling_cfg, &mode);

    if let Some(budget) = intent.get("budget_tokens").and_then(Value::as_i64) {
        let thinking_ok = !matches!(mode.as_str(), "off" | "default")
            && body
                .get("thinking")
                .and_then(Value::as_object)
                .and_then(|t| t.get("type"))
                .and_then(Value::as_str)
                == Some("enabled");
        if !thinking_ok {
            return Err(contract_err(
                "unrepresentable_budget",
                "destination cannot represent an explicit reasoning budget",
            ));
        }
        let min_b = r
            .get("min_budget_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let max_b = r
            .get("max_budget_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(1_000_000);
        if !(min_b..=max_b).contains(&budget) {
            return Err(contract_err(
                "unsupported_budget",
                "requested reasoning budget exceeds destination bounds",
            ));
        }
        if let Some(t) = body.get_mut("thinking").and_then(Value::as_object_mut) {
            t.insert("budget_tokens".into(), json!(budget));
        }
    }

    let actual = native_intent(&body)?;
    body.insert(
        "_reasoning_resolution".into(),
        json!({
            "requested": requested,
            "effective": effective,
            "source": "profile",
            "reason": reason,
            "requestedValue": value.unwrap_or_default(),
            "actualMode": actual.get("mode").and_then(Value::as_str).unwrap_or("default"),
            "actualValue": actual.get("value").and_then(Value::as_str).unwrap_or(""),
        }),
    );
    Ok(body)
}

#[allow(clippy::too_many_arguments)]
fn finalize_reasoning_common(
    body: &mut Map<String, Value>,
    intent: &Map<String, Value>,
    inference_profile: Option<&Map<String, Value>>,
    requested: &str,
    effective: &str,
    source: &str,
    reason: &str,
    mode: &str,
    value: Option<&str>,
    enabled: bool,
    fmt: &str,
    resolved: Option<&str>,
    set_effort: bool,
) -> Result<(), RpcError> {
    let empty = Map::new();
    let r = inference_profile
        .and_then(|p| p.get("reasoning"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if set_effort {
        if let Some(res) = resolved {
            if enabled || fmt == "reasoning_effort" {
                let effort_field = r
                    .get("effort_field")
                    .and_then(Value::as_str)
                    .unwrap_or("reasoning_effort");
                body.insert(effort_field.to_owned(), Value::String(res.to_owned()));
            }
        }
    }
    let sampling_cfg = inference_profile
        .and_then(|p| p.get("sampling"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    apply_sampling(body, sampling_cfg, mode);

    if let Some(budget) = intent.get("budget_tokens").and_then(Value::as_i64) {
        let thinking_ok = !matches!(mode, "off" | "default")
            && body
                .get("thinking")
                .and_then(Value::as_object)
                .and_then(|t| t.get("type"))
                .and_then(Value::as_str)
                == Some("enabled");
        if !thinking_ok {
            return Err(contract_err(
                "unrepresentable_budget",
                "destination cannot represent an explicit reasoning budget",
            ));
        }
        let min_b = r
            .get("min_budget_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let max_b = r
            .get("max_budget_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(1_000_000);
        if !(min_b..=max_b).contains(&budget) {
            return Err(contract_err(
                "unsupported_budget",
                "requested reasoning budget exceeds destination bounds",
            ));
        }
        if let Some(t) = body.get_mut("thinking").and_then(Value::as_object_mut) {
            t.insert("budget_tokens".into(), json!(budget));
        }
    }

    let actual = native_intent(body)?;
    body.insert(
        "_reasoning_resolution".into(),
        json!({
            "requested": requested,
            "effective": effective,
            "source": source,
            "reason": reason,
            "requestedValue": value.unwrap_or(""),
            "actualMode": actual.get("mode").and_then(Value::as_str).unwrap_or("default"),
            "actualValue": actual.get("value").and_then(Value::as_str).unwrap_or(""),
        }),
    );
    Ok(())
}

fn post_legacy_checks(
    body: &Map<String, Value>,
    mode: &str,
    value: Option<&str>,
    strict: bool,
    has_profile: bool,
    effective: &mut String,
    reason: &mut String,
) -> Result<(), RpcError> {
    let actual = native_intent(body)?;
    let actual_mode = actual
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let actual_value = actual.get("value").and_then(Value::as_str);

    if mode == "off" && actual_mode != "off" {
        *effective = actual_mode.to_owned();
        *reason = "disable_not_verified".to_owned();
        if has_profile && strict {
            return Err(contract_err(
                "cannot_disable",
                "destination cannot guarantee reasoning off",
            ));
        }
    }
    if has_profile && strict {
        if mode == "exact" && (actual_mode != "exact" || actual_value != value) {
            return Err(contract_err(
                "unsupported_effort",
                "destination cannot represent exact effort",
            ));
        }
        if matches!(mode, "enabled" | "lowest" | "preset")
            && matches!(actual_mode, "off" | "default")
        {
            return Err(contract_err(
                "unsupported_reasoning",
                "destination reasoning support is not declared",
            ));
        }
    }
    Ok(())
}

/// Unified Rust compiler for `_compile_legacy_or_plugin` (`lib/llm/reasoning.py:211-292`).
/// Runs the full legacy compilation inline when no external Python dialect plugin is required,
/// or returns a structured `needs_plugin` / `needs_legacy_plugin` handoff so Python invokes
/// `plugin.apply_build(...)` and finishes via `finalize_plugin`.
#[allow(clippy::too_many_arguments)]
pub fn compile_legacy_or_plugin(
    body_in: &Map<String, Value>,
    model: &str,
    inference_profile: Option<&Map<String, Value>>,
    thinking_format: &str,
    plugin_registered: bool,
    legacy_plugin_registered: bool,
    facts: Option<&crate::reasoning_legacy::LegacyModelFacts>,
) -> Result<Value, RpcError> {
    let mut body = body_in.clone();
    if !body.contains_key("_reasoning_intent") {
        let ni = native_intent(&body)?;
        body.insert("_reasoning_intent".into(), Value::Object(ni));
    }
    let intent_val = body
        .get("_reasoning_intent")
        .cloned()
        .unwrap_or(Value::Null);
    validate_intent(&intent_val)?;
    let intent = intent_val.as_object().unwrap().clone();
    body.insert("_reasoning_intent".into(), Value::Object(intent.clone()));

    let requested = intent
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    let value = intent
        .get("value")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let strict = intent
        .get("strict")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    clear_reasoning_fields(&mut body);
    if let Some(sampling) = intent.get("sampling").and_then(Value::as_object) {
        for (k, v) in sampling {
            body.insert(k.clone(), v.clone());
        }
    }

    let empty = Map::new();
    let r = inference_profile
        .and_then(|p| p.get("reasoning"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let legacy_unconfigured = inference_profile.is_none()
        || r.get("support")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty());

    let mut mode = requested.clone();
    let mut effective = requested.clone();
    let mut reason = "matched".to_owned();

    if legacy_unconfigured {
        let source = "legacy";
        let wire_fmt = r
            .get("wire_format")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(thinking_format);
        let mut legacy_value = value.as_deref().unwrap_or("medium");
        if mode == "preset"
            && !strict
            && matches!(
                legacy_value,
                "opus" | "qwen" | "gemini" | "minimax" | "doubao" | "off" | "low"
            )
        {
            legacy_value = "medium";
        }
        let mut log_infos: Vec<String> = Vec::new();
        if mode != "default" {
            let temperature = body.remove("temperature").unwrap_or_else(|| json!(1.0));
            let thinking_enabled = mode != "off";
            if !wire_fmt.is_empty() && legacy_plugin_registered {
                return Ok(json!({
                    "stage": "needs_legacy_plugin",
                    "plugin_dialect": wire_fmt,
                    "thinking_enabled": thinking_enabled,
                    "temperature": temperature,
                    "effort": legacy_value,
                    "body": Value::Object(body),
                    "ctx": {
                        "requested": requested,
                        "effective": effective,
                        "source": source,
                        "reason": reason,
                        "mode": mode,
                        "value": value,
                        "strict": strict,
                        "has_profile": inference_profile.is_some(),
                        "fmt": wire_fmt,
                        "enabled": thinking_enabled,
                        "resolved": Value::Null,
                    },
                }));
            }
            let default_facts = crate::reasoning_legacy::LegacyModelFacts::default();
            let used_facts = facts.unwrap_or(&default_facts);
            log_infos = crate::reasoning_legacy::apply_legacy_to_body(
                &mut body,
                model,
                wire_fmt,
                thinking_enabled,
                Some(&temperature),
                Some(legacy_value),
                used_facts,
            );
        }
        post_legacy_checks(
            &body,
            &mode,
            value.as_deref(),
            strict,
            inference_profile.is_some(),
            &mut effective,
            &mut reason,
        )?;
        finalize_reasoning_common(
            &mut body,
            &intent,
            inference_profile,
            &requested,
            &effective,
            source,
            &reason,
            &mode,
            value.as_deref(),
            mode != "off",
            wire_fmt,
            None,
            false,
        )?;
        return Ok(json!({
            "stage": "done",
            "body": Value::Object(body),
            "log_infos": log_infos,
        }));
    }

    // Configured profile with non-builtin (plugin) dialect
    let source = "profile";
    let support = r
        .get("support")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if mode == "off" && !strict && support == "unknown" {
        mode = "default".to_owned();
        effective = "default".to_owned();
        reason = "disable_not_verified".to_owned();
    }
    let (fmt, enabled, resolved, next_mode) =
        resolve_reasoning_control(r, &mode, value.as_deref(), plugin_registered)?;
    mode = next_mode;

    if requested != "default"
        && mode == "default"
        && r.get("effort_knowledge").and_then(Value::as_str) == Some("undocumented")
    {
        effective = "default".to_owned();
        reason = "effort_undocumented_fell_back_to_default".to_owned();
    }
    if requested == "off" && enabled && reason == "matched" {
        effective = "lowest".to_owned();
        reason = "disable_unavailable_fell_back_to_lowest".to_owned();
    } else if requested == "preset" && value.is_some() && resolved != value && reason == "matched" {
        effective = "preset".to_owned();
        reason = "preset_clamped_to_representable".to_owned();
    }

    if mode != "default" && support != "unsupported" {
        if !plugin_registered {
            return Err(contract_err(
                "unknown_dialect",
                "destination dialect is not registered",
            ));
        }
        let temp = body.get("temperature").cloned().unwrap_or(Value::Null);
        return Ok(json!({
            "stage": "needs_plugin",
            "plugin_dialect": fmt,
            "thinking_enabled": enabled,
            "temperature": temp,
            "effort": resolved,
            "body": Value::Object(body),
            "ctx": {
                "requested": requested,
                "effective": effective,
                "source": source,
                "reason": reason,
                "mode": mode,
                "value": value,
                "strict": strict,
                "has_profile": true,
                "fmt": fmt,
                "enabled": enabled,
                "resolved": resolved,
            },
        }));
    }

    finalize_reasoning_common(
        &mut body,
        &intent,
        inference_profile,
        &requested,
        &effective,
        source,
        &reason,
        &mode,
        value.as_deref(),
        enabled,
        &fmt,
        resolved.as_deref(),
        false,
    )?;
    Ok(json!({
        "stage": "done",
        "body": Value::Object(body),
        "log_infos": [],
    }))
}

/// Complete compilation after an external Python dialect plugin's `apply_build` mutated `body`.
pub fn finalize_plugin(
    body_in: &Map<String, Value>,
    ctx: &Map<String, Value>,
    inference_profile: Option<&Map<String, Value>>,
    is_legacy_plugin: bool,
    facts: Option<&crate::reasoning_legacy::LegacyModelFacts>,
) -> Result<Map<String, Value>, RpcError> {
    let mut body = body_in.clone();
    let intent = body
        .get("_reasoning_intent")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let requested = ctx
        .get("requested")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let mut effective = ctx
        .get("effective")
        .and_then(Value::as_str)
        .unwrap_or(requested)
        .to_owned();
    let source = ctx
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("profile");
    let mut reason = ctx
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("matched")
        .to_owned();
    let mode = ctx.get("mode").and_then(Value::as_str).unwrap_or("default");
    let value = ctx.get("value").and_then(Value::as_str);
    let strict = ctx.get("strict").and_then(Value::as_bool).unwrap_or(false);
    let has_profile = ctx
        .get("has_profile")
        .and_then(Value::as_bool)
        .unwrap_or(inference_profile.is_some());
    let fmt = ctx.get("fmt").and_then(Value::as_str).unwrap_or("none");
    let enabled = ctx.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let resolved = ctx.get("resolved").and_then(Value::as_str);

    if is_legacy_plugin {
        if let Some(f) = facts {
            crate::reasoning_legacy::prune_family_params(&mut body, f);
        }
        post_legacy_checks(
            &body,
            mode,
            value,
            strict,
            has_profile,
            &mut effective,
            &mut reason,
        )?;
        finalize_reasoning_common(
            &mut body,
            &intent,
            inference_profile,
            requested,
            &effective,
            source,
            &reason,
            mode,
            value,
            enabled,
            fmt,
            resolved,
            false,
        )?;
    } else {
        finalize_reasoning_common(
            &mut body,
            &intent,
            inference_profile,
            requested,
            &effective,
            source,
            &reason,
            mode,
            value,
            enabled,
            fmt,
            resolved,
            true,
        )?;
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capture_and_clamp() {
        let intent = capture_intent(
            None,
            Some(&json!("high")),
            None,
            Some(&json!("medium")),
            &json!(0.7),
            None,
        )
        .unwrap();
        assert_eq!(intent["mode"], "preset");
        assert_eq!(intent["value"], "high");

        let selectable: Vec<String> = ["default", "low", "medium"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(clamp_reasoning_depth(&selectable, "high"), "medium");
        assert_eq!(clamp_reasoning_depth(&selectable, "off"), "low");
    }
}
