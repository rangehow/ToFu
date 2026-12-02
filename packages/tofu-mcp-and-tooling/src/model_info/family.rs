//! Model family predicates, GPT-5.6 contract, effort ladders, max output, and video budget.

use std::collections::HashSet;
use std::fs;
use std::sync::OnceLock;

use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::model_info::ModelInfoState;

pub const DEFAULT_UNKNOWN_MAX_OUTPUT: i64 = 16384;

fn glm_ver_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"glm[-_.]?(\d{1,2})(?!\d)(?:[-_.](\d{1,2})(?!\d))?").expect("valid regex")
    })
}

fn gpt5_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"gpt-[56](?!\d)").expect("valid regex"))
}

fn gpt_gen_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"gpt-(\d{1,2})(?!\d)(?:[.\-](\d{1,2})(?!\d))?").expect("valid regex")
    })
}

fn deepseek_ver_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"deepseek[-_.]?v(\d)(?:[-_.]?(\d))?(?!\d)").expect("valid regex")
    })
}

fn family_sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-_.:]+").expect("valid regex"))
}

pub fn is_claude(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("claude") || m.contains("anthropic") || m.contains("fable")
}

pub fn claude_line_version(model: &str, line: &str) -> Option<(i64, i64)> {
    if !is_claude(model) {
        return None;
    }
    let m = model.to_lowercase();
    let needle = line.to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let bytes = m.as_bytes();
    let mut start = 0;
    while let Some(pos) = m[start..].find(&needle) {
        let mut idx = start + pos + needle.len();
        if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
            idx += 1;
        }
        let d1_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        let d1_len = idx - d1_start;
        if (1..=2).contains(&d1_len) {
            let major: i64 = m[d1_start..idx].parse().ok()?;
            let mut minor: i64 = 0;
            if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
                let d2_start = idx + 1;
                let mut j = d2_start;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let d2_len = j - d2_start;
                if (1..=2).contains(&d2_len) {
                    minor = m[d2_start..j].parse().unwrap_or(0);
                }
            }
            return Some((major, minor));
        }
        start = start + pos + 1;
    }
    None
}

pub fn is_claude_opus_47(model: &str) -> bool {
    matches!(claude_line_version(model, "opus"), Some(v) if v >= (4, 7))
}

pub fn is_longcat(model: &str) -> bool {
    model.to_lowercase().contains("longcat")
}

pub fn is_qwen(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("qwen") || m.contains("qwq") || m.contains("qvq")
}

pub fn is_gemini(model: &str) -> bool {
    model.to_lowercase().contains("gemini")
}

pub fn is_minimax(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("minimax") || m == "m2-her"
}

pub fn is_doubao(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("doubao") || m.contains("seed")
}

pub fn is_glm(model: &str) -> bool {
    model.to_lowercase().contains("glm")
}

pub fn glm_line_version(model: &str) -> Option<(i64, i64)> {
    if !is_glm(model) {
        return None;
    }
    let m = model.to_lowercase();
    let caps = glm_ver_re().captures(&m).ok()??;
    let major: i64 = caps.get(1)?.as_str().parse().ok()?;
    let minor: i64 = caps
        .get(2)
        .and_then(|g| g.as_str().parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}

pub fn is_glm53(model: &str) -> bool {
    matches!(glm_line_version(model), Some(v) if v >= (5, 3))
}

pub fn is_kimi(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("kimi") || m.contains("moonshot")
}

pub fn is_kimi_k3(model: &str) -> bool {
    model.to_lowercase().contains("kimi-k3")
}

pub fn is_kimi_k27_code(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("kimi-k2.7-code") || m.contains("kimi-k2-7-code")
}

pub fn is_ernie(model: &str) -> bool {
    model.to_lowercase().contains("ernie")
}

pub fn is_gpt(model: &str) -> bool {
    model.to_lowercase().contains("gpt")
}

pub fn is_gpt5(model: &str) -> bool {
    let m = model.to_lowercase();
    gpt5_re().is_match(&m).unwrap_or(false)
}

pub fn gpt_generation(model: &str) -> (i64, i64) {
    let m = model.to_lowercase();
    let Ok(Some(caps)) = gpt_gen_re().captures(&m) else {
        return (0, 0);
    };
    let major: i64 = caps
        .get(1)
        .and_then(|g| g.as_str().parse().ok())
        .unwrap_or(0);
    let minor: i64 = caps
        .get(2)
        .and_then(|g| g.as_str().parse().ok())
        .unwrap_or(0);
    (major, minor)
}

pub fn is_gpt_56(model: &str) -> bool {
    gpt_generation(model) >= (5, 6)
}

pub fn is_deepseek(model: &str) -> bool {
    model.to_lowercase().contains("deepseek")
}

pub fn deepseek_line_version(model: &str) -> Option<(i64, i64)> {
    if !is_deepseek(model) {
        return None;
    }
    let m = model.to_lowercase();
    let caps = deepseek_ver_re().captures(&m).ok()??;
    let major: i64 = caps.get(1)?.as_str().parse().ok()?;
    let minor: i64 = caps
        .get(2)
        .and_then(|g| g.as_str().parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}

pub fn is_muse_spark(model: &str) -> bool {
    model.to_lowercase().contains("muse-spark")
}

pub fn is_muse_ember(model: &str) -> bool {
    model.to_lowercase().contains("muse-ember")
}

pub fn is_grok(model: &str) -> bool {
    model.to_lowercase().contains("grok")
}

pub fn op_family_probe(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let res = match kind {
        "claude" => is_claude(model),
        "claude_opus_47" => is_claude_opus_47(model),
        "longcat" => is_longcat(model),
        "qwen" => is_qwen(model),
        "gemini" => is_gemini(model),
        "minimax" => is_minimax(model),
        "doubao" => is_doubao(model),
        "glm" => is_glm(model),
        "glm53" => is_glm53(model),
        "kimi" => is_kimi(model),
        "kimi_k3" => is_kimi_k3(model),
        "kimi_k27_code" => is_kimi_k27_code(model),
        "ernie" => is_ernie(model),
        "gpt" => is_gpt(model),
        "gpt5" => is_gpt5(model),
        "gpt_56" => is_gpt_56(model),
        "deepseek" => is_deepseek(model),
        "muse_spark" => is_muse_spark(model),
        "muse_ember" => is_muse_ember(model),
        "grok" => is_grok(model),
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown family probe: {kind}"
            )))
        }
    };
    Ok(Value::Bool(res))
}

pub fn op_claude_line_version(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let line = payload.get("line").and_then(Value::as_str).unwrap_or("");
    Ok(match claude_line_version(model, line) {
        Some((maj, min)) => json!([maj, min]),
        None => Value::Null,
    })
}

pub fn op_glm_line_version(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(match glm_line_version(model) {
        Some((maj, min)) => json!([maj, min]),
        None => Value::Null,
    })
}

pub fn op_deepseek_line_version(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    Ok(match deepseek_line_version(model) {
        Some((maj, min)) => json!([maj, min]),
        None => Value::Null,
    })
}

pub fn op_load_gpt56_contract(state: &mut ModelInfoState, payload: &Value) -> RpcResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::runtime_error("missing GPT-5.6 contract path"))?;
    let raw = fs::read_to_string(path)
        .map_err(|e| RpcError::runtime_error(format!("failed to read {path}: {e}")))?;
    let doc: Value = serde_json::from_str(&raw)
        .map_err(|e| RpcError::runtime_error(format!("invalid GPT-5.6 contract: {path}: {e}")))?;
    let contract = doc
        .get("contract")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::runtime_error(format!("invalid GPT-5.6 contract: {path}")))?;
    let models = contract
        .get("models")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| RpcError::runtime_error(format!("invalid GPT-5.6 contract: {path}")))?;
    let offerings = doc
        .get("offering_recipes")
        .or_else(|| doc.get("models"))
        .and_then(Value::as_array);
    let mut template_ids: HashSet<String> = HashSet::new();
    if let Some(arr) = offerings {
        for item in arr {
            if let Some(mid) = item
                .as_object()
                .and_then(|o| o.get("model_id"))
                .and_then(Value::as_str)
            {
                template_ids.insert(mid.to_owned());
            }
        }
    }
    let mut missing: Vec<&str> = models
        .keys()
        .map(String::as_str)
        .filter(|k| !template_ids.contains(*k))
        .collect();
    if !missing.is_empty() {
        missing.sort();
        return Err(RpcError::runtime_error(format!(
            "GPT-5.6 contract models missing from OpenAI template: {}",
            missing.join(", ")
        )));
    }
    state.gpt56_model_ids = models.keys().map(|k| k.to_lowercase()).collect();
    state.gpt56_context_window = contract
        .get("context_window")
        .and_then(Value::as_i64)
        .unwrap_or(1_050_000);
    state.gpt56_max_output_tokens = contract
        .get("max_output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(128_000);
    state.gpt56_default_effort = contract
        .get("default_reasoning_effort")
        .and_then(Value::as_str)
        .unwrap_or("medium")
        .to_owned();
    state.gpt56_efforts = contract
        .get("reasoning_efforts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    state.gpt56_loaded = true;
    Ok(json!({
        "template": doc,
        "contract": Value::Object(contract.clone()),
    }))
}

pub fn is_official_gpt56_model(state: &ModelInfoState, model: &str) -> bool {
    let key = model.trim().to_lowercase();
    if state.gpt56_loaded {
        return state.gpt56_model_ids.contains(&key);
    }
    matches!(
        key.as_str(),
        "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" | "gpt-5.6"
    )
}

pub fn normalize_gpt56_reasoning_effort(state: &ModelInfoState, value: Option<&str>) -> String {
    let default_effort = if state.gpt56_loaded && !state.gpt56_default_effort.is_empty() {
        state.gpt56_default_effort.as_str()
    } else {
        "medium"
    };
    let requested = value
        .filter(|s| !s.is_empty())
        .unwrap_or(default_effort)
        .trim()
        .to_lowercase();
    let normalized = match requested.as_str() {
        "off" | "minimal" => "none",
        "ultra" => "max",
        other => other,
    };
    let allowed = if state.gpt56_loaded && !state.gpt56_efforts.is_empty() {
        state.gpt56_efforts.iter().any(|e| e == normalized)
    } else {
        matches!(
            normalized,
            "none" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    };
    if allowed {
        normalized.to_owned()
    } else {
        default_effort.to_owned()
    }
}

pub fn op_gpt56_normalize_effort(state: &ModelInfoState, payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").and_then(Value::as_str);
    Ok(Value::String(normalize_gpt56_reasoning_effort(state, val)))
}

pub fn op_gpt56_pricing_rows(payload: &Value) -> RpcResult<Value> {
    let contract = payload
        .get("contract")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("contract must be an object"))?;
    let models = contract
        .get("models")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("contract.models must be an object"))?;
    let ctx_window = contract
        .get("context_window")
        .and_then(Value::as_i64)
        .unwrap_or(1_050_000);
    let threshold = contract
        .get("long_context_threshold")
        .and_then(Value::as_i64)
        .unwrap_or(272_000);
    let cache_write_mul = contract
        .get("cache_write_mul")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let default_cache_read_mul = contract
        .get("cache_read_mul")
        .and_then(Value::as_f64)
        .unwrap_or(0.1);

    let mut rows = Map::new();
    for (model_id, spec_val) in models {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let input_price = spec.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let output_price = spec.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        let cache_read_mul = if input_price > 0.0 {
            spec.get("cached_input")
                .and_then(Value::as_f64)
                .map(|c| c / input_price)
                .unwrap_or(default_cache_read_mul)
        } else {
            default_cache_read_mul
        };
        let name = spec.get("name").and_then(Value::as_str).unwrap_or("");
        rows.insert(
            model_id.clone(),
            json!({
                "input": input_price,
                "output": output_price,
                "cacheWriteMul": cache_write_mul,
                "cacheReadMul": cache_read_mul,
                "name": name,
                "contextTiers": [
                    {
                        "id": "ctx_le_272000",
                        "maxPromptTokens": threshold,
                        "input": input_price,
                        "output": output_price,
                        "cacheWriteMul": cache_write_mul,
                        "cacheReadMul": cache_read_mul,
                    },
                    {
                        "id": "ctx_gt_272000",
                        "maxPromptTokens": ctx_window,
                        "input": input_price * 2.0,
                        "output": output_price * 1.5,
                        "cacheWriteMul": cache_write_mul,
                        "cacheReadMul": cache_read_mul,
                    }
                ]
            }),
        );
    }
    Ok(Value::Object(rows))
}

pub fn op_gpt56_slot_configs(payload: &Value) -> RpcResult<Value> {
    let template = payload
        .get("template")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("template must be an object"))?;
    let contract = payload
        .get("contract")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("contract must be an object"))?;
    let models = contract
        .get("models")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("contract.models must be an object"))?;
    let offerings = template
        .get("offering_recipes")
        .or_else(|| template.get("models"))
        .and_then(Value::as_array);
    let mut tpl_by_id: Map<String, Value> = Map::new();
    if let Some(arr) = offerings {
        for item in arr {
            if let Some(mid) = item
                .as_object()
                .and_then(|o| o.get("model_id"))
                .and_then(Value::as_str)
            {
                tpl_by_id.insert(mid.to_owned(), item.clone());
            }
        }
    }
    let mut rows = Map::new();
    for (model_id, spec_val) in models {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let role = spec
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("flagship");
        let mut caps = vec!["text", "vision", "thinking"];
        if matches!(role, "balanced" | "high_volume") {
            caps.push("cheap");
        }
        let latency = match role {
            "balanced" => 3000,
            "high_volume" => 1800,
            _ => 5000,
        };
        let rpm = tpl_by_id
            .get(model_id)
            .and_then(Value::as_object)
            .and_then(|o| o.get("rpm"))
            .and_then(Value::as_i64)
            .filter(|&r| r != 0)
            .unwrap_or(30);
        let cost = spec.get("output").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0;
        rows.insert(
            model_id.clone(),
            json!({
                "caps": caps,
                "rpm": rpm,
                "latency": latency,
                "cost": cost,
            }),
        );
    }
    Ok(Value::Object(rows))
}

pub fn op_effort_maps() -> RpcResult<Value> {
    Ok(json!({
        "gemini": {
            "off": "minimal", "minimal": "minimal",
            "low": "low", "medium": "medium",
            "high": "high", "xhigh": "high", "max": "high", "ultra": "high"
        },
        "gpt": {
            "off": "minimal", "minimal": "minimal",
            "low": "low", "medium": "medium",
            "high": "high", "xhigh": "high", "max": "high", "ultra": "high"
        },
        "kimi_k3": {
            "off": "low", "minimal": "low", "low": "low",
            "medium": "high", "high": "high",
            "xhigh": "max", "max": "max", "ultra": "max"
        },
        "glm52": {
            "off": "none", "minimal": "minimal", "none": "none",
            "low": "low", "medium": "medium",
            "high": "high", "xhigh": "xhigh", "max": "max", "ultra": "max"
        },
        "glm53": {
            "off": "low", "minimal": "low", "none": "low",
            "low": "low", "medium": "high", "high": "high",
            "xhigh": "max", "max": "max", "ultra": "max"
        },
        "muse_spark": {
            "off": "minimal", "minimal": "minimal", "none": "minimal",
            "low": "low", "medium": "medium", "high": "high",
            "xhigh": "xhigh", "max": "xhigh", "ultra": "xhigh"
        },
        "grok": {
            "off": "low", "minimal": "low", "none": "low",
            "low": "low", "medium": "medium", "high": "high",
            "xhigh": "xhigh", "max": "xhigh", "ultra": "xhigh"
        }
    }))
}

pub fn op_reasoning_effort(state: &ModelInfoState, payload: &Value) -> RpcResult<Value> {
    let family = payload.get("family").and_then(Value::as_str).unwrap_or("");
    let effort = payload.get("effort").and_then(Value::as_str);
    let thinking_enabled = payload
        .get("thinking_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let req = effort
        .filter(|s| !s.is_empty())
        .unwrap_or("medium")
        .to_lowercase();

    let out: String = match family {
        "gemini" => {
            if !thinking_enabled {
                "minimal".to_owned()
            } else {
                match req.as_str() {
                    "off" | "minimal" => "minimal",
                    "low" => "low",
                    "medium" => "medium",
                    "high" | "xhigh" | "max" | "ultra" => "high",
                    _ => "medium",
                }
                .to_owned()
            }
        }
        "gpt" => {
            let gen = gpt_generation(model);
            let is_spark = model.to_lowercase().contains("codex-spark");
            if !thinking_enabled {
                if is_spark || gen >= (6, 0) {
                    "low".to_owned()
                } else if gen >= (5, 3) {
                    "none".to_owned()
                } else {
                    "minimal".to_owned()
                }
            } else if is_spark && matches!(req.as_str(), "off" | "minimal" | "none") {
                "low".to_owned()
            } else if gen >= (6, 0) {
                if matches!(req.as_str(), "off" | "minimal" | "none") {
                    "low".to_owned()
                } else {
                    normalize_gpt56_reasoning_effort(state, Some(&req))
                }
            } else if gen >= (5, 6) {
                normalize_gpt56_reasoning_effort(state, Some(&req))
            } else if gen >= (5, 3) {
                match req.as_str() {
                    "off" | "minimal" | "none" => "none",
                    "low" => "low",
                    "medium" => "medium",
                    "high" => "high",
                    "xhigh" | "max" | "ultra" => "xhigh",
                    _ => "medium",
                }
                .to_owned()
            } else {
                match req.as_str() {
                    "off" | "minimal" => "minimal",
                    "low" => "low",
                    "medium" => "medium",
                    "high" | "xhigh" | "max" | "ultra" => "high",
                    _ => "medium",
                }
                .to_owned()
            }
        }
        "kimi_k3" => {
            if !thinking_enabled {
                "low".to_owned()
            } else {
                match req.as_str() {
                    "off" | "minimal" | "low" => "low",
                    "medium" | "high" => "high",
                    "xhigh" | "max" | "ultra" => "max",
                    _ => "high",
                }
                .to_owned()
            }
        }
        "glm" => {
            let v = glm_line_version(model);
            let is_53 = matches!(v, Some(ver) if ver >= (5, 3));
            if !thinking_enabled {
                if is_53 { "low" } else { "none" }.to_owned()
            } else if is_53 {
                match req.as_str() {
                    "off" | "minimal" | "none" | "low" => "low",
                    "medium" | "high" => "high",
                    "xhigh" | "max" | "ultra" => "max",
                    _ => "high",
                }
                .to_owned()
            } else {
                match req.as_str() {
                    "off" | "none" => "none",
                    "minimal" => "minimal",
                    "low" => "low",
                    "medium" => "medium",
                    "high" => "high",
                    "xhigh" => "xhigh",
                    "max" | "ultra" => "max",
                    _ => "medium",
                }
                .to_owned()
            }
        }
        "muse_spark" => {
            if !thinking_enabled {
                "minimal".to_owned()
            } else {
                match req.as_str() {
                    "off" | "minimal" | "none" => "minimal",
                    "low" => "low",
                    "medium" => "medium",
                    "high" => "high",
                    "xhigh" | "max" | "ultra" => "xhigh",
                    _ => "medium",
                }
                .to_owned()
            }
        }
        "grok" => {
            if !thinking_enabled {
                "low".to_owned()
            } else {
                match req.as_str() {
                    "off" | "minimal" | "none" | "low" => "low",
                    "medium" => "medium",
                    "high" => "high",
                    "xhigh" | "max" | "ultra" => "xhigh",
                    _ => "high",
                }
                .to_owned()
            }
        }
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown effort family: {family}"
            )))
        }
    };
    Ok(Value::String(out))
}

pub fn qwen_max_output(model: &str) -> i64 {
    let m = model.to_lowercase();
    if m.contains("qwq") || m.contains("coder") {
        65536
    } else if m.contains("qvq") {
        32768
    } else if m.contains("turbo") {
        16384
    } else if m.contains("plus") || m.contains("max") || m.contains("flash") || m.contains("vl") {
        32768
    } else {
        16384
    }
}

pub fn minimax_max_output(model: &str) -> i64 {
    if model.to_lowercase().contains("her") {
        2048
    } else {
        65536
    }
}

pub fn ernie_max_output(model: &str) -> i64 {
    let m = model.to_lowercase();
    if m.contains("5.0") || m.contains("x1.1") {
        65536
    } else if m.contains("x1") && m.contains("turbo") {
        28160
    } else if m.contains("speed") || m.contains("lite") {
        4096
    } else if m.contains("vl") {
        16384
    } else if m.contains("4.5") && m.contains("turbo") {
        12288
    } else {
        16384
    }
}

pub fn deepseek_max_output(model: &str) -> i64 {
    let m = model.to_lowercase();
    if let Some(gen) = deepseek_line_version(model) {
        return if gen >= (4, 0) { 384000 } else { 8192 };
    }
    let tokens: Vec<&str> = family_sep_re()
        .split(&m)
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.get(1).copied() == Some("flash") || tokens.get(1).copied() == Some("pro") {
        return 384000;
    }
    if m.contains("reasoner") || m.contains("r1") {
        return 65536;
    }
    8192
}

pub fn kimi_max_output(model: &str) -> i64 {
    let m = model.to_lowercase();
    if m.contains("moonshot-v1") {
        16384
    } else if m.contains("kimi-k3.1-pro") {
        1048576
    } else {
        32768
    }
}

pub fn gpt_max_output(state: &ModelInfoState, model: &str) -> i64 {
    if is_official_gpt56_model(state, model) {
        if state.gpt56_loaded {
            state.gpt56_max_output_tokens
        } else {
            128000
        }
    } else {
        32768
    }
}

pub fn family_output_limit(state: &ModelInfoState, model: &str) -> i64 {
    if is_longcat(model) {
        65536
    } else if is_qwen(model) {
        qwen_max_output(model)
    } else if is_gemini(model) {
        65536
    } else if is_minimax(model) {
        minimax_max_output(model)
    } else if is_kimi(model) {
        kimi_max_output(model)
    } else if is_doubao(model) {
        16384
    } else if is_ernie(model) {
        ernie_max_output(model)
    } else if is_gpt(model) {
        gpt_max_output(state, model)
    } else if is_glm(model) {
        131072
    } else if is_deepseek(model) {
        deepseek_max_output(model)
    } else if is_muse_spark(model) {
        943718
    } else if is_muse_ember(model) {
        524288
    } else if is_claude(model) {
        128000
    } else {
        DEFAULT_UNKNOWN_MAX_OUTPUT
    }
}

pub fn op_max_output(state: &ModelInfoState, payload: &Value) -> RpcResult<Value> {
    let family = payload
        .get("family")
        .and_then(Value::as_str)
        .unwrap_or("any");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let limit = match family {
        "any" => family_output_limit(state, model),
        "qwen" => qwen_max_output(model),
        "minimax" => minimax_max_output(model),
        "ernie" => ernie_max_output(model),
        "deepseek" => deepseek_max_output(model),
        "kimi" => kimi_max_output(model),
        "gpt" => gpt_max_output(state, model),
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown max_output family: {family}"
            )))
        }
    };
    Ok(json!(limit))
}

pub fn op_video_frame_budget(payload: &Value) -> RpcResult<Value> {
    let has_vision = payload
        .get("has_vision")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !has_vision {
        return Ok(json!(0));
    }
    let claude = payload
        .get("is_claude")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ctx = payload
        .get("ctx_tokens")
        .and_then(Value::as_i64)
        .filter(|&c| c > 0)
        .unwrap_or(128_000);
    let avg_frame_bytes = payload
        .get("avg_frame_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    const FLOOR: i64 = 4;
    const CLAUDE_CAP: i64 = 40;
    const TOKENS_PER_FRAME: f64 = 1500.0;
    const CONTEXT_SHARE: f64 = 0.30;
    const WIRE_BYTES_CAP: i64 = 8 * 1024 * 1024;

    let mut cap: Option<i64> = if claude { Some(CLAUDE_CAP) } else { None };
    let ctx_frames = FLOOR.max(((ctx as f64 * CONTEXT_SHARE) / TOKENS_PER_FRAME).floor() as i64);
    cap = Some(cap.map(|c| c.min(ctx_frames)).unwrap_or(ctx_frames));
    if avg_frame_bytes > 0 {
        let wire_frames = FLOOR.max(WIRE_BYTES_CAP / avg_frame_bytes);
        cap = Some(cap.unwrap().min(wire_frames));
    }
    Ok(json!(FLOOR.max(cap.unwrap_or(FLOOR))))
}
