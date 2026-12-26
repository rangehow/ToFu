//! Declared inference profile validation, metadata import, resolution, and
//! media fact validation — ported from `packages/tofu-model-routing/src` and
//! `packages/tofu-core-utils/src/pricing`.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RoutingError;
use crate::json_util::{
    as_exact_i64, as_finite_f64, as_plain_object, contains_nonfinite, is_nonfinite_sentinel,
    py_int_or, py_text_or_empty,
};

const RESPONSES_REBINDABLE_DIALECTS: &[&str] = &[
    "",
    "thinking_type",
    "enable_thinking",
    "chat_template_kwargs",
    "reasoning_split",
];

const OMIT_PARAMS: &[&str] = &[
    "temperature",
    "top_p",
    "top_k",
    "presence_penalty",
    "frequency_penalty",
    "stop",
];

fn token_pattern_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.-]+$").expect("static token pattern regex"))
}

fn is_valid_token(s: &str) -> bool {
    let len = s.chars().count();
    (1..=64).contains(&len) && token_pattern_re().is_match(s)
}

fn check_schema_inference_profile(value: &Value) -> bool {
    let Some(obj) = as_plain_object(value) else {
        return false;
    };
    for (key, val) in obj {
        match key.as_str() {
            "features" => {
                let Some(fmap) = as_plain_object(val) else {
                    return false;
                };
                if fmap.len() > 64 {
                    return false;
                }
                for (fk, fv) in fmap {
                    if !is_valid_token(fk) {
                        return false;
                    }
                    if !matches!(fv.as_str(), Some("supported" | "unsupported" | "unknown")) {
                        return false;
                    }
                }
            }
            "reasoning" => {
                if !check_schema_reasoning(val) {
                    return false;
                }
            }
            "responses" => {
                let Some(rmap) = as_plain_object(val) else {
                    return false;
                };
                for (rk, rv) in rmap {
                    if rk != "feature_profile" {
                        return false;
                    }
                    if !matches!(rv.as_str(), Some("compatible" | "openai" | "codex")) {
                        return false;
                    }
                }
            }
            "sampling" => {
                if !check_schema_sampling(val) {
                    return false;
                }
            }
            "source" => {
                let Some(s) = val.as_str() else {
                    return false;
                };
                let len = s.chars().count();
                if !(1..=128).contains(&len) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn check_schema_reasoning(val: &Value) -> bool {
    let Some(rmap) = as_plain_object(val) else {
        return false;
    };
    for (rk, rv) in rmap {
        match rk.as_str() {
            "can_disable" => {
                if !(rv.is_boolean() || rv.is_null()) {
                    return false;
                }
            }
            "default_budget_tokens" | "max_budget_tokens" | "min_budget_tokens" => {
                let Some(n) = as_exact_i64(rv) else {
                    return false;
                };
                if !(1..=1_000_000).contains(&n) {
                    return false;
                }
            }
            "default_effort" | "disabled_effort" | "wire_format" => {
                let Some(s) = rv.as_str() else {
                    return false;
                };
                if !is_valid_token(s) {
                    return false;
                }
            }
            "display" => {
                if !matches!(rv.as_str(), Some("summarized" | "omitted")) {
                    return false;
                }
            }
            "effort_field" => {
                if !matches!(rv.as_str(), Some("effort" | "reasoning_effort")) {
                    return false;
                }
            }
            "effort_knowledge" => {
                if rv.as_str() != Some("undocumented") {
                    return false;
                }
            }
            "effort_map" => {
                let Some(emap) = as_plain_object(rv) else {
                    return false;
                };
                if emap.len() > 16 {
                    return false;
                }
                for (ek, ev) in emap {
                    if !is_valid_token(ek) {
                        return false;
                    }
                    let Some(evs) = ev.as_str() else {
                        return false;
                    };
                    if !is_valid_token(evs) {
                        return false;
                    }
                }
            }
            "enabled_type" => {
                if !matches!(rv.as_str(), Some("enabled" | "adaptive")) {
                    return false;
                }
            }
            "preserve_history" => {
                if !matches!(
                    rv.as_str(),
                    Some("none" | "replay" | "clear_thinking_false" | "keep_all")
                ) {
                    return false;
                }
            }
            "support" => {
                if !matches!(rv.as_str(), Some("supported" | "unsupported" | "unknown")) {
                    return false;
                }
            }
            "supported_efforts" => {
                let Some(arr) = rv.as_array() else {
                    return false;
                };
                if arr.len() > 32 {
                    return false;
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return false;
                    };
                    if !is_valid_token(s) || !seen.insert(s) {
                        return false;
                    }
                }
            }
            "thinking_extra" => {
                let Some(tmap) = as_plain_object(rv) else {
                    return false;
                };
                if tmap.len() > 16 {
                    return false;
                }
                for (tk, tv) in tmap {
                    let len = tk.chars().count();
                    if !(1..=64).contains(&len) {
                        return false;
                    }
                    let ok = match tv {
                        Value::Null | Value::Bool(_) => true,
                        Value::Number(_) => true,
                        Value::String(s) => s.chars().count() <= 256,
                        other if is_nonfinite_sentinel(other) => true, // caught by finite check next
                        _ => false,
                    };
                    if !ok {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn check_schema_sampling(val: &Value) -> bool {
    let Some(smap) = as_plain_object(val) else {
        return false;
    };
    for (sk, sv) in smap {
        match sk.as_str() {
            "disabled_temperature"
            | "enabled_temperature"
            | "max_temperature"
            | "min_temperature" => {
                if !(sv.is_number() || is_nonfinite_sentinel(sv)) {
                    return false;
                }
            }
            "omit" | "omit_params" => {
                let Some(arr) = sv.as_array() else {
                    return false;
                };
                if arr.len() > 6 {
                    return false;
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return false;
                    };
                    if !OMIT_PARAMS.contains(&s) || !seen.insert(s) {
                        return false;
                    }
                }
            }
            "temperature" => {
                let ok = match sv {
                    Value::String(s) => matches!(s.as_str(), "allow" | "omit"),
                    Value::Number(_) => true,
                    other if is_nonfinite_sentinel(other) => true,
                    _ => false,
                };
                if !ok {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Validate an inference profile without coercion; reject invalid schemas,
/// non-finite numbers, reversed bounds, and inconsistent effort ladders.
pub fn validate_inference_profile(
    value: &Value,
    field: &str,
) -> Result<Map<String, Value>, RoutingError> {
    if !check_schema_inference_profile(value) {
        return Err(
            RoutingError::routing(format!("{field}: invalid inference profile")).with_field(field),
        );
    }
    if contains_nonfinite(value) {
        return Err(
            RoutingError::routing(format!("{field} numbers must be finite")).with_field(field),
        );
    }
    let Some(result) = value.as_object().cloned() else {
        return Err(
            RoutingError::routing(format!("{field}: invalid inference profile")).with_field(field),
        );
    };

    for (section, low, high, default_keys) in [
        (
            "reasoning",
            "min_budget_tokens",
            "max_budget_tokens",
            &["default_budget_tokens"][..],
        ),
        (
            "sampling",
            "min_temperature",
            "max_temperature",
            &["temperature", "enabled_temperature", "disabled_temperature"][..],
        ),
    ] {
        if let Some(row) = result.get(section).and_then(Value::as_object) {
            let low_val = row.get(low).and_then(as_finite_f64);
            let high_val = row.get(high).and_then(as_finite_f64);
            if let (Some(lo), Some(hi)) = (low_val, high_val) {
                if lo > hi {
                    return Err(RoutingError::routing(format!(
                        "{field}.{section} bounds are reversed"
                    ))
                    .with_field(field));
                }
            }
            for &key in default_keys {
                if let Some(num) = row.get(key).and_then(as_finite_f64) {
                    if low_val.is_some_and(|lo| num < lo) || high_val.is_some_and(|hi| num > hi) {
                        return Err(RoutingError::routing(format!(
                            "{field}.{section}.{key} exceeds bounds"
                        ))
                        .with_field(field));
                    }
                }
            }
        }
    }

    if let Some(reasoning) = result.get("reasoning").and_then(Value::as_object) {
        let efforts: Option<Vec<&str>> = reasoning
            .get("supported_efforts")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect());

        if efforts
            .as_ref()
            .is_some_and(|efforts| efforts.contains(&"persistent"))
            || reasoning.get("default_effort").and_then(Value::as_str) == Some("persistent")
        {
            return Err(RoutingError::routing(format!(
                "{field}.reasoning: persistent is a mode, not a fixed effort"
            ))
            .with_field(field));
        }
        if let (Some(effs), Some(def)) = (
            efforts.as_ref(),
            reasoning.get("default_effort").and_then(Value::as_str),
        ) {
            if !effs.contains(&def) {
                return Err(RoutingError::routing(format!(
                    "{field}.reasoning.default_effort is not supported"
                ))
                .with_field(field));
            }
        }
        if reasoning.get("effort_knowledge").and_then(Value::as_str) == Some("undocumented") {
            let ok = reasoning.get("support").and_then(Value::as_str) == Some("supported")
                && reasoning.get("wire_format").and_then(Value::as_str) == Some("reasoning_effort")
                && reasoning.get("can_disable").and_then(Value::as_bool) == Some(false)
                && ![
                    "supported_efforts",
                    "default_effort",
                    "disabled_effort",
                    "effort_map",
                ]
                .iter()
                .any(|k| reasoning.contains_key(*k));
            if !ok {
                return Err(RoutingError::routing(format!(
                    "{field}.reasoning undocumented effort requires default-only controls"
                ))
                .with_field(field));
            }
        }
        if let Some(effs) = efforts.as_ref() {
            if let Some(dis) = reasoning.get("disabled_effort").and_then(Value::as_str) {
                if !effs.contains(&dis) {
                    return Err(RoutingError::routing(format!(
                        "{field}.reasoning.disabled_effort is not supported"
                    ))
                    .with_field(field));
                }
            }
            if let Some(emap) = reasoning.get("effort_map").and_then(Value::as_object) {
                if emap
                    .values()
                    .any(|v| v.as_str().is_none_or(|t| !effs.contains(&t)))
                {
                    return Err(RoutingError::routing(format!(
                        "{field}.reasoning.effort_map target is not supported"
                    ))
                    .with_field(field));
                }
            }
            if effs.is_empty()
                && reasoning.get("support").and_then(Value::as_str) == Some("supported")
                && reasoning.get("wire_format").and_then(Value::as_str) == Some("reasoning_effort")
            {
                return Err(RoutingError::routing(format!(
                    "{field}.reasoning effort wire requires a nonempty ladder"
                ))
                .with_field(field));
            }
        }
    }

    Ok(result)
}

/// Import explicit profiles and declared catalog efforts without name guesses.
pub fn profile_from_metadata(
    row: &Value,
    source: &str,
) -> Result<Map<String, Value>, RoutingError> {
    let Some(obj) = as_plain_object(row) else {
        return Ok(Map::new());
    };
    let mut result = Map::new();
    let mut reasoning = Map::new();
    if let Some(levels) = obj
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
    {
        let mut efforts: Vec<String> = Vec::new();
        for item in levels {
            let effort = if let Some(m) = as_plain_object(item) {
                m.get("effort").and_then(Value::as_str)
            } else {
                item.as_str()
            };
            if let Some(e) = effort {
                if !e.is_empty() && !efforts.iter().any(|existing| existing == e) {
                    efforts.push(e.to_owned());
                }
            }
        }
        if !efforts.is_empty() {
            reasoning.insert(
                "supported_efforts".into(),
                Value::Array(efforts.into_iter().map(Value::String).collect()),
            );
            reasoning.insert("support".into(), Value::String("supported".into()));
        }
    }
    if let Some(def_level) = obj.get("default_reasoning_level") {
        if crate::json_util::py_truthy(Some(def_level)) {
            reasoning.insert("default_effort".into(), def_level.clone());
        }
    }
    if !reasoning.is_empty() {
        result.insert("reasoning".into(), Value::Object(reasoning));
    }
    if let Some(wf) = obj.get("thinking_format") {
        if crate::json_util::py_truthy(Some(wf)) {
            let r = result
                .entry("reasoning".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(rmap) = r.as_object_mut() {
                rmap.insert("wire_format".into(), wf.clone());
            }
        }
    }
    if let Some(rp) = obj.get("responses_profile") {
        if crate::json_util::py_truthy(Some(rp)) {
            let mut resp = Map::new();
            resp.insert("feature_profile".into(), rp.clone());
            result.insert("responses".into(), Value::Object(resp));
        }
    }
    if let Some(explicit) = obj.get("inference_profile") {
        if !explicit.is_null() {
            let validated = validate_inference_profile(explicit, "inference_profile")?;
            for (key, value) in validated {
                if matches!(key.as_str(), "reasoning" | "sampling" | "responses") {
                    let section = result
                        .entry(key.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let (Some(sec_map), Some(val_map)) =
                        (section.as_object_mut(), value.as_object())
                    {
                        if key == "reasoning"
                            && (matches!(
                                val_map.get("support").and_then(Value::as_str),
                                Some("unsupported" | "unknown")
                            ) || val_map.get("effort_knowledge").and_then(Value::as_str)
                                == Some("undocumented"))
                        {
                            sec_map.clear();
                        }
                        for (k, v) in val_map {
                            sec_map.insert(k.clone(), v.clone());
                        }
                    }
                } else {
                    result.insert(key, value);
                }
            }
        }
    }
    if !result.is_empty() && !result.contains_key("source") {
        result.insert("source".into(), Value::String(source.to_owned()));
    }
    validate_inference_profile(&Value::Object(result), "inference_profile")
}

/// Merge model -> offering -> connection -> deployment inference profiles.
pub fn resolve_inference_profile(
    model: Option<&Value>,
    offering: Option<&Value>,
    connection: Option<&Value>,
    deployment: Option<&Value>,
) -> Result<Map<String, Value>, RoutingError> {
    let mut result = Map::new();
    for entity in [model, offering, connection, deployment] {
        let Some(entity_obj) = entity.and_then(as_plain_object) else {
            continue;
        };
        let Some(profile) = entity_obj
            .get("inference_profile")
            .and_then(as_plain_object)
        else {
            continue;
        };
        for (section, value) in profile {
            if matches!(section.as_str(), "reasoning" | "sampling" | "responses") {
                let prev_val = result
                    .entry(section.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                let Some(previous) = prev_val.as_object_mut() else {
                    continue;
                };
                let Some(val_map) = as_plain_object(value) else {
                    continue;
                };
                if section == "reasoning"
                    && matches!(
                        val_map.get("support").and_then(Value::as_str),
                        Some("unsupported" | "unknown")
                    )
                {
                    previous.clear();
                }
                if section == "reasoning"
                    && val_map.get("effort_knowledge").and_then(Value::as_str)
                        == Some("undocumented")
                {
                    for k in [
                        "supported_efforts",
                        "default_effort",
                        "disabled_effort",
                        "effort_map",
                    ] {
                        previous.shift_remove(k);
                    }
                }
                if section == "reasoning"
                    && val_map.get("effort_knowledge").and_then(Value::as_str)
                        != Some("undocumented")
                    && (val_map.contains_key("supported_efforts")
                        || (val_map.contains_key("wire_format")
                            && val_map.get("wire_format").and_then(Value::as_str)
                                != Some("reasoning_effort"))
                        || val_map.get("can_disable").and_then(Value::as_bool) == Some(true))
                {
                    previous.shift_remove("effort_knowledge");
                }
                if section == "reasoning" {
                    if let Some(new_efforts) =
                        val_map.get("supported_efforts").and_then(Value::as_array)
                    {
                        let contains_effort = |needle: Option<&Value>| -> bool {
                            needle.is_some_and(|n| new_efforts.iter().any(|e| e == n))
                        };
                        for k in ["default_effort", "disabled_effort"] {
                            if !val_map.contains_key(k) && !contains_effort(previous.get(k)) {
                                previous.shift_remove(k);
                            }
                        }
                        if !val_map.contains_key("effort_map") {
                            if let Some(prev_emap) =
                                previous.get("effort_map").and_then(Value::as_object)
                            {
                                let mut filtered = Map::new();
                                for (alias, target) in prev_emap {
                                    if new_efforts.iter().any(|e| e == target) {
                                        filtered.insert(alias.clone(), target.clone());
                                    }
                                }
                                previous.insert("effort_map".into(), Value::Object(filtered));
                            }
                        }
                        let effective_wire = val_map
                            .get("wire_format")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or_else(|| previous.get("wire_format").and_then(Value::as_str));
                        let has_none = new_efforts.iter().any(|e| e.as_str() == Some("none"));
                        if !val_map.contains_key("can_disable")
                            && previous.get("can_disable").and_then(Value::as_bool) == Some(true)
                            && effective_wire == Some("reasoning_effort")
                            && !has_none
                            && !contains_effort(previous.get("disabled_effort"))
                        {
                            previous.insert("can_disable".into(), Value::Bool(false));
                        }
                    }
                    // When an offering or deployment overrides a disableable
                    // creator model to always-on reasoning (`can_disable: false`),
                    // drop any inherited `disabled_effort` so merged profiles
                    // always pass schema validation cleanly.
                    if val_map.get("can_disable").and_then(Value::as_bool) == Some(false)
                        && !val_map.contains_key("disabled_effort")
                    {
                        previous.shift_remove("disabled_effort");
                    }
                }
                for (k, v) in val_map {
                    previous.insert(k.clone(), v.clone());
                }
            } else if section == "features" {
                if let Some(val_map) = as_plain_object(value) {
                    let feats = result
                        .entry("features".to_owned())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(fmap) = feats.as_object_mut() {
                        for (k, v) in val_map {
                            fmap.insert(k.clone(), v.clone());
                        }
                    }
                }
            } else {
                result.insert(section.clone(), value.clone());
            }
        }
    }

    // `responses_custom_tool` never inherits — only deployment declares it.
    let deployment_declared_custom_tool = deployment
        .and_then(as_plain_object)
        .and_then(|d| d.get("inference_profile"))
        .and_then(as_plain_object)
        .and_then(|p| p.get("features"))
        .and_then(as_plain_object)
        .and_then(|f| f.get("responses_custom_tool"))
        .cloned();
    if let Some(features) = result.get_mut("features").and_then(Value::as_object_mut) {
        if features.contains_key("responses_custom_tool") {
            match deployment_declared_custom_tool {
                None | Some(Value::Null) => {
                    features.shift_remove("responses_custom_tool");
                }
                Some(declared) => {
                    features.insert("responses_custom_tool".into(), declared);
                }
            }
        }
    }

    let conn_proto = connection
        .and_then(as_plain_object)
        .and_then(|c| c.get("protocol"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut unsupported = false;
    if let Some(reasoning) = result.get_mut("reasoning").and_then(Value::as_object_mut) {
        let support = reasoning
            .get("support")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let has_efforts = reasoning
            .get("supported_efforts")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let wire_format = reasoning
            .get("wire_format")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if matches!(conn_proto, "openai_responses" | "responses")
            && support == "supported"
            && has_efforts
            && RESPONSES_REBINDABLE_DIALECTS.contains(&wire_format.as_str())
        {
            reasoning.insert(
                "wire_format".into(),
                Value::String("reasoning_effort".into()),
            );
            reasoning.shift_remove("effort_field");
        }
        if support == "unsupported" {
            unsupported = true;
        }
    }
    if unsupported {
        let mut unsup = Map::new();
        unsup.insert("support".into(), Value::String("unsupported".into()));
        unsup.insert("wire_format".into(), Value::String("none".into()));
        result.insert("reasoning".into(), Value::Object(unsup));
        if let Some(sampling) = result.get_mut("sampling").and_then(Value::as_object_mut) {
            sampling.shift_remove("enabled_temperature");
        }
    }
    validate_inference_profile(&Value::Object(result), "inference_profile")
}

/// Identical protocol/profile propagation for pooled and request-scoped slots.
pub fn candidate_inference_metadata(
    model: Option<&Value>,
    offering: Option<&Value>,
    connection: Option<&Value>,
    deployment: Option<&Value>,
) -> Result<Value, RoutingError> {
    let bind = |row: Option<&Value>| -> Result<Value, RoutingError> {
        let mut obj = row.and_then(as_plain_object).cloned().unwrap_or_default();
        let prof = match row {
            Some(v) => profile_from_metadata(v, "configured")?,
            None => Map::new(),
        };
        obj.insert("inference_profile".into(), Value::Object(prof));
        Ok(Value::Object(obj))
    };
    let bound_model = bind(model)?;
    let bound_offering = bind(offering)?;
    let bound_connection = bind(connection)?;
    let bound_deployment = bind(deployment)?;
    let mut profile = resolve_inference_profile(
        Some(&bound_model),
        Some(&bound_offering),
        Some(&bound_connection),
        Some(&bound_deployment),
    )?;
    let reasoning = profile
        .entry("reasoning".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(rmap) = reasoning.as_object_mut() {
        rmap.entry("support".to_owned())
            .or_insert_with(|| Value::String("unknown".into()));
    }

    let mut windows: Vec<i64> = Vec::new();
    if let Some(w) = offering
        .and_then(as_plain_object)
        .and_then(|o| o.get("context_window"))
        .filter(|v| !v.is_null())
    {
        windows.push(py_int_or(Some(w), 0));
    }
    let fallback_source = model
        .and_then(as_plain_object)
        .or_else(|| offering.and_then(as_plain_object));
    if let Some(w) = fallback_source
        .and_then(|s| s.get("context_window"))
        .filter(|v| !v.is_null())
    {
        windows.push(py_int_or(Some(w), 0));
    }
    let context_window = windows
        .into_iter()
        .min()
        .map(|w| Value::Number(w.into()))
        .unwrap_or(Value::Null);

    let wf = profile
        .get("reasoning")
        .and_then(Value::as_object)
        .and_then(|r| r.get("wire_format"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let conn_tf = connection
        .and_then(as_plain_object)
        .map(|c| py_text_or_empty(c.get("thinking_format")))
        .unwrap_or_default();
    let thinking_format = if !wf.is_empty() {
        wf.to_owned()
    } else {
        conn_tf
    };
    let responses_profile = profile
        .get("responses")
        .and_then(Value::as_object)
        .and_then(|r| r.get("feature_profile"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    Ok(json!({
        "context_window": context_window,
        "inference_profile": Value::Object(profile),
        "thinking_format": thinking_format,
        "responses_profile": responses_profile,
    }))
}

fn aspect_ratio_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[1-9][0-9]{0,2}:[1-9][0-9]{0,2}$").expect("static aspect ratio regex")
    })
}

fn audio_format_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9]{1,16}$").expect("static audio format regex"))
}

fn media_size_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([1-9][0-9]{1,4}x[1-9][0-9]{1,4}|auto)$").expect("static media size regex")
    })
}

pub fn validate_media_pricing(value: &Value, field: &str) -> Result<Value, RoutingError> {
    let err = || RoutingError::routing(format!("{field}: invalid mediaPricing")).with_field(field);
    if contains_nonfinite(value) {
        return Err(err());
    }
    let Some(obj) = as_plain_object(value) else {
        return Err(err());
    };
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "currency" | "rates"))
    {
        return Err(err());
    }
    if !matches!(
        obj.get("currency").and_then(Value::as_str),
        Some("USD" | "CNY")
    ) {
        return Err(err());
    }
    let Some(rates) = obj.get("rates").and_then(Value::as_array) else {
        return Err(err());
    };
    if rates.is_empty() || rates.len() > 32 {
        return Err(err());
    }
    for rate in rates {
        let Some(rmap) = as_plain_object(rate) else {
            return Err(err());
        };
        if rmap
            .keys()
            .any(|k| !matches!(k.as_str(), "estimated" | "price" | "tier" | "unit"))
        {
            return Err(err());
        }
        if !matches!(
            rmap.get("unit").and_then(Value::as_str),
            Some(
                "per_image"
                    | "per_second"
                    | "per_request"
                    | "per_minute"
                    | "per_million_characters"
            )
        ) {
            return Err(err());
        }
        let Some(price) = rmap.get("price").and_then(as_finite_f64) else {
            return Err(err());
        };
        if price < 0.0 {
            return Err(err());
        }
        if let Some(est) = rmap.get("estimated") {
            if !est.is_boolean() {
                return Err(err());
            }
        }
        if let Some(tier) = rmap.get("tier") {
            let Some(ts) = tier.as_str() else {
                return Err(err());
            };
            let len = ts.chars().count();
            if !(1..=128).contains(&len) {
                return Err(err());
            }
        }
    }
    Ok(value.clone())
}

fn check_media_modalities(val: &Value) -> bool {
    let Some(arr) = val.as_array() else {
        return false;
    };
    if arr.is_empty() || arr.len() > 4 {
        return false;
    }
    let mut seen = BTreeSet::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            return false;
        };
        if !matches!(s, "text" | "image" | "video" | "audio") || !seen.insert(s) {
            return false;
        }
    }
    true
}

pub fn validate_media_profile(value: &Value, field: &str) -> Result<Value, RoutingError> {
    let err = || RoutingError::routing(format!("{field}: invalid mediaProfile")).with_field(field);
    if contains_nonfinite(value) {
        return Err(err());
    }
    let Some(obj) = as_plain_object(value) else {
        return Err(err());
    };
    for (k, v) in obj {
        match k.as_str() {
            "aspect_ratios" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 32 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err());
                    };
                    if !aspect_ratio_re().is_match(s) || !seen.insert(s) {
                        return Err(err());
                    }
                }
            }
            "audio_formats" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 32 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err());
                    };
                    if !audio_format_re().is_match(s) || !seen.insert(s) {
                        return Err(err());
                    }
                }
            }
            "durations_s" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 32 {
                    return Err(err());
                }
                let mut seen: Vec<f64> = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(n) = as_finite_f64(item) else {
                        return Err(err());
                    };
                    if !(n > 0.0 && n <= 86400.0) {
                        return Err(err());
                    }
                    if seen.contains(&n) {
                        return Err(err());
                    }
                    seen.push(n);
                }
            }
            "input_modalities" | "output_modalities" => {
                if !check_media_modalities(v) {
                    return Err(err());
                }
            }
            "max_audio_bytes" | "max_input_chars" => {
                let Some(n) = as_exact_i64(v) else {
                    return Err(err());
                };
                if n < 1 {
                    return Err(err());
                }
            }
            "max_outputs" => {
                let Some(n) = as_exact_i64(v) else {
                    return Err(err());
                };
                if !(1..=1000).contains(&n) {
                    return Err(err());
                }
            }
            "native_audio" => {
                if !v.is_boolean() {
                    return Err(err());
                }
            }
            "resolutions" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 16 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err());
                    };
                    let len = s.chars().count();
                    if !(1..=32).contains(&len) || !seen.insert(s) {
                        return Err(err());
                    }
                }
            }
            "sizes" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 32 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err());
                    };
                    if !media_size_re().is_match(s) || !seen.insert(s) {
                        return Err(err());
                    }
                }
            }
            "voices" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 256 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err());
                    };
                    let len = s.chars().count();
                    if !(1..=64).contains(&len) || !seen.insert(s) {
                        return Err(err());
                    }
                }
            }
            "generation_modality" => {
                let Some(s) = v.as_str() else {
                    return Err(err());
                };
                if !matches!(s, "image" | "video" | "music" | "speech") {
                    return Err(err());
                }
            }
            "execution_protocol" => {
                let Some(s) = v.as_str() else {
                    return Err(err());
                };
                if !matches!(s, "sync" | "async_poll" | "sse_stream") {
                    return Err(err());
                }
            }
            "fps_options" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 16 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(n) = as_exact_i64(item) else {
                        return Err(err());
                    };
                    if !(1..=240).contains(&n) || !seen.insert(n) {
                        return Err(err());
                    }
                }
            }
            "supports_first_last_frame"
            | "supports_edit"
            | "supports_lyrics"
            | "supports_instrumental" => {
                if !v.is_boolean() {
                    return Err(err());
                }
            }
            "styles" => {
                let Some(arr) = v.as_array() else {
                    return Err(err());
                };
                if arr.is_empty() || arr.len() > 64 {
                    return Err(err());
                }
                let mut seen = BTreeSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(err());
                    };
                    let len = s.chars().count();
                    if !(1..=64).contains(&len) || !seen.insert(s) {
                        return Err(err());
                    }
                }
            }
            _ => return Err(err()),
        }
    }
    Ok(value.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_inference_profile_accepts_valid_and_rejects_bad_schema_bounds_and_efforts() {
        let valid = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "supported_efforts": ["none", "low", "medium", "high"],
                "default_effort": "medium",
                "disabled_effort": "none",
                "effort_map": {"fast": "low"},
                "can_disable": true,
                "min_budget_tokens": 1024,
                "max_budget_tokens": 16384,
                "default_budget_tokens": 4096,
                "display": "summarized",
                "preserve_history": "replay",
                "thinking_extra": {"budget_mode": "strict", "flag": true},
            },
            "sampling": {
                "min_temperature": 0.0,
                "max_temperature": 2.0,
                "temperature": 0.7,
                "enabled_temperature": 1.0,
                "disabled_temperature": 0.2,
                "omit_params": ["top_k", "stop"],
            },
            "responses": {"feature_profile": "openai"},
            "features": {"structured_outputs": "supported", "responses_custom_tool": "supported"},
            "source": "official_catalog",
        });
        let validated = validate_inference_profile(&valid, "model.inference_profile").unwrap();
        assert_eq!(validated["reasoning"]["default_effort"], "medium");

        // Unknown top-level section rejected.
        let err = validate_inference_profile(&json!({"unknown_sec": {}}), "ip").unwrap_err();
        assert_eq!(err.field, "ip");
        assert_eq!(err.message, "ip: invalid inference profile");

        // Non-finite sentinel rejected.
        let err = validate_inference_profile(
            &json!({"sampling": {"temperature": {"__tofu_nonfinite__": "NaN"}}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(err.message, "ip numbers must be finite");

        // Reversed budget & temperature bounds rejected.
        let err = validate_inference_profile(
            &json!({"reasoning": {"min_budget_tokens": 4096, "max_budget_tokens": 1024}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(err.message, "ip.reasoning bounds are reversed");

        let err = validate_inference_profile(
            &json!({"sampling": {"min_temperature": 1.5, "max_temperature": 0.5}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(err.message, "ip.sampling bounds are reversed");

        // Out-of-bounds default budget / temperature rejected.
        let err = validate_inference_profile(
            &json!({"reasoning": {"min_budget_tokens": 1024, "max_budget_tokens": 4096, "default_budget_tokens": 8192}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "ip.reasoning.default_budget_tokens exceeds bounds"
        );

        let err = validate_inference_profile(
            &json!({"sampling": {"min_temperature": 0.0, "max_temperature": 1.0, "enabled_temperature": 1.2}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "ip.sampling.enabled_temperature exceeds bounds"
        );

        // Unsupported default_effort, disabled_effort, effort_map target rejected.
        let err = validate_inference_profile(
            &json!({"reasoning": {"supported_efforts": ["low", "high"], "default_effort": "max"}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(err.message, "ip.reasoning.default_effort is not supported");

        let err = validate_inference_profile(
            &json!({"reasoning": {"supported_efforts": ["low", "high"], "disabled_effort": "off"}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(err.message, "ip.reasoning.disabled_effort is not supported");

        let err = validate_inference_profile(
            &json!({"reasoning": {"supported_efforts": ["low"], "effort_map": {"x": "high"}}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "ip.reasoning.effort_map target is not supported"
        );

        // Empty supported_efforts with support=supported & wire_format=reasoning_effort rejected.
        let err = validate_inference_profile(
            &json!({"reasoning": {"support": "supported", "wire_format": "reasoning_effort", "supported_efforts": []}}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(
            err.message,
            "ip.reasoning effort wire requires a nonempty ladder"
        );

        // effort_knowledge=undocumented requires default-only controls.
        let ok_undoc = validate_inference_profile(
            &json!({"reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "effort_knowledge": "undocumented",
            }}),
            "ip",
        )
        .unwrap();
        assert_eq!(ok_undoc["reasoning"]["effort_knowledge"], "undocumented");

        let bad_undoc = validate_inference_profile(
            &json!({"reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "effort_knowledge": "undocumented",
                "supported_efforts": ["low"],
            }}),
            "ip",
        )
        .unwrap_err();
        assert_eq!(
            bad_undoc.message,
            "ip.reasoning undocumented effort requires default-only controls"
        );
    }

    #[test]
    fn resolve_inference_profile_merges_layers_isolates_custom_tool_and_rebinds_responses() {
        let model = json!({
            "context_window": 200_000,
            "inference_profile": {
                "reasoning": {
                    "support": "supported",
                    "wire_format": "thinking_type",
                    "effort_field": "effort",
                    "supported_efforts": ["none", "low", "medium", "high"],
                    "default_effort": "high",
                    "disabled_effort": "none",
                    "effort_map": {"fast": "low", "deep": "high"},
                    "can_disable": true,
                },
                "features": {
                    "structured_outputs": "supported",
                    "responses_custom_tool": "supported",
                },
            }
        });
        // Offering narrows supported_efforts to ["low", "medium"], dropping stale default/disabled/map & flipping can_disable=false.
        let offering = json!({
            "context_window": 128_000,
            "inference_profile": {
                "reasoning": {
                    "supported_efforts": ["low", "medium"],
                    "wire_format": "reasoning_effort",
                },
                "responses": {"feature_profile": "codex"},
            }
        });
        let connection = json!({"protocol": "openai_responses"});
        let deployment_without_custom_tool = json!({"inference_profile": {}});

        let resolved = resolve_inference_profile(
            Some(&model),
            Some(&offering),
            Some(&connection),
            Some(&deployment_without_custom_tool),
        )
        .unwrap();
        assert_eq!(
            resolved["reasoning"]["supported_efforts"],
            json!(["low", "medium"])
        );
        assert!(resolved["reasoning"].get("default_effort").is_none());
        assert!(resolved["reasoning"].get("disabled_effort").is_none());
        assert_eq!(resolved["reasoning"]["effort_map"], json!({"fast": "low"}));
        assert_eq!(resolved["reasoning"]["can_disable"], false);
        // `responses_custom_tool` never inherits from model!
        assert!(resolved["features"].get("responses_custom_tool").is_none());
        assert_eq!(resolved["features"]["structured_outputs"], "supported");

        // When deployment explicitly declares responses_custom_tool, it survives.
        let deployment_with_custom_tool = json!({
            "inference_profile": {"features": {"responses_custom_tool": "supported"}}
        });
        let resolved_dep = resolve_inference_profile(
            Some(&model),
            None,
            Some(&connection),
            Some(&deployment_with_custom_tool),
        )
        .unwrap();
        // openai_responses rebinds `thinking_type` -> `reasoning_effort` and drops `effort_field`.
        assert_eq!(resolved_dep["reasoning"]["wire_format"], "reasoning_effort");
        assert!(resolved_dep["reasoning"].get("effort_field").is_none());
        assert_eq!(
            resolved_dep["features"]["responses_custom_tool"],
            "supported"
        );

        // Overriding support="unsupported" wipes reasoning to {support: unsupported, wire_format: none} and strips enabled_temperature.
        let model_with_temp = json!({
            "inference_profile": {
                "reasoning": {"support": "supported", "wire_format": "reasoning_effort", "supported_efforts": ["low"]},
                "sampling": {"temperature": 0.5, "enabled_temperature": 1.0},
            }
        });
        let off_unsup = json!({
            "inference_profile": {"reasoning": {"support": "unsupported"}}
        });
        let cleared =
            resolve_inference_profile(Some(&model_with_temp), Some(&off_unsup), None, None)
                .unwrap();
        assert_eq!(
            cleared["reasoning"],
            json!({"support": "unsupported", "wire_format": "none"})
        );
        assert!(cleared["sampling"].get("enabled_temperature").is_none());
        assert_eq!(cleared["sampling"]["temperature"], 0.5);

        // candidate_inference_metadata picks min context_window and propagates thinking_format & responses_profile.
        let meta = candidate_inference_metadata(
            Some(&model),
            Some(&offering),
            Some(&connection),
            Some(&deployment_without_custom_tool),
        )
        .unwrap();
        assert_eq!(meta["context_window"], 128_000);
        assert_eq!(meta["thinking_format"], "reasoning_effort");
        assert_eq!(meta["responses_profile"], "codex");
    }

    #[test]
    fn profile_from_metadata_imports_reasoning_levels_and_resets_when_explicitly_unsupported() {
        let row = json!({
            "supported_reasoning_levels": [
                {"effort": "low"},
                "medium",
                {"effort": "low"},
            ],
            "default_reasoning_level": "medium",
            "thinking_format": "reasoning_effort",
            "responses_profile": "openai",
        });
        let imported = profile_from_metadata(&row, "provider_catalog").unwrap();
        assert_eq!(imported["source"], "provider_catalog");
        assert_eq!(imported["reasoning"]["support"], "supported");
        assert_eq!(
            imported["reasoning"]["supported_efforts"],
            json!(["low", "medium"])
        );
        assert_eq!(imported["reasoning"]["default_effort"], "medium");
        assert_eq!(imported["responses"]["feature_profile"], "openai");

        // Explicit inference_profile with support=unsupported overrides imported levels cleanly.
        let mut override_row = row.as_object().unwrap().clone();
        override_row.insert(
            "inference_profile".into(),
            json!({"reasoning": {"support": "unsupported"}}),
        );
        let cleared = profile_from_metadata(&Value::Object(override_row), "configured").unwrap();
        assert_eq!(cleared["reasoning"], json!({"support": "unsupported"}));
    }

    #[test]
    fn validate_media_pricing_and_profile_enforce_schemas_bounds_and_uniqueness() {
        let valid_pricing = json!({
            "currency": "USD",
            "rates": [
                {"unit": "per_image", "price": 0.04, "tier": "1024x1024", "estimated": false},
                {"unit": "per_second", "price": 0.0},
            ]
        });
        assert_eq!(
            validate_media_pricing(&valid_pricing, "media_pricing").unwrap(),
            valid_pricing
        );

        for bad_pricing in [
            json!({"currency": "EUR", "rates": [{"unit": "per_image", "price": 0.01}]}),
            json!({"currency": "USD", "rates": []}),
            json!({"currency": "USD", "rates": [{"unit": "per_token", "price": 0.01}]}),
            json!({"currency": "USD", "rates": [{"unit": "per_image", "price": -0.01}]}),
            json!({"currency": "USD", "rates": [{"unit": "per_image", "price": 0.01, "estimated": "yes"}]}),
            json!({"currency": "USD", "rates": [{"unit": "per_image", "price": 0.01, "tier": ""}]}),
            json!({"currency": "USD", "rates": [{"unit": "per_image", "price": 0.01}], "extra": 1}),
        ] {
            let err = validate_media_pricing(&bad_pricing, "mp").unwrap_err();
            assert_eq!(err.field, "mp");
            assert_eq!(err.message, "mp: invalid mediaPricing");
        }

        let valid_profile = json!({
            "input_modalities": ["text", "image"],
            "output_modalities": ["video", "audio"],
            "aspect_ratios": ["16:9", "1:1"],
            "sizes": ["1024x1024", "auto"],
            "durations_s": [5, 10.5, 86400],
            "audio_formats": ["mp3", "wav"],
            "resolutions": ["720p", "1080p"],
            "voices": ["alloy", "nova"],
            "max_audio_bytes": 25_000_000,
            "max_input_chars": 4096,
            "max_outputs": 4,
            "native_audio": true,
        });
        assert_eq!(
            validate_media_profile(&valid_profile, "media_profile").unwrap(),
            valid_profile
        );

        for bad_profile in [
            json!({"unknown_key": true}),
            json!({"input_modalities": ["text", "text"]}),
            json!({"output_modalities": ["3d"]}),
            json!({"aspect_ratios": ["0:9"]}),
            json!({"aspect_ratios": ["16:9", "16:9"]}),
            json!({"sizes": ["10x10x10"]}),
            json!({"durations_s": [0]}),
            json!({"durations_s": [86401]}),
            json!({"durations_s": [5, 5]}),
            json!({"audio_formats": ["MP3"]}),
            json!({"max_outputs": 0}),
            json!({"max_outputs": 1001}),
            json!({"max_input_chars": 0}),
            json!({"native_audio": "true"}),
            json!({"voices": [""]}),
            json!({"resolutions": ["720p", "720p"]}),
        ] {
            let err = validate_media_profile(&bad_profile, "prof").unwrap_err();
            assert_eq!(err.field, "prof");
            assert_eq!(err.message, "prof: invalid mediaProfile");
        }
    }
}
