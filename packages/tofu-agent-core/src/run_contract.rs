//! Pure-Rust public agent-run request translation and terminal/evidence projection.
//!
//! Mirrors `lib/agent_core/run_contract.py`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::events::py_repr_str;
use crate::policy::apply_headless_personal_defaults_in_place;
use crate::CoreError;

pub const AGENT_EVIDENCE_VERSION: &str = "tofu.agent-runtime-evidence/v1";

pub const THINKING_DEPTHS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

pub const TOOL_TAG_ENTRIES: &[(&str, &str, bool, Option<&str>)] = &[
    ("search", "searchMode", false, Some("multi")),
    ("search:multi", "searchMode", false, Some("multi")),
    ("fetch", "fetchEnabled", true, None),
    ("memory", "memoryEnabled", true, None),
    ("mcp", "mcpEnabled", true, None),
    ("browser", "browserEnabled", true, None),
    ("desktop", "desktopEnabled", true, None),
    ("code_exec", "codeExecEnabled", true, None),
    ("image_gen", "imageGenEnabled", true, None),
    ("human_guidance", "humanGuidanceEnabled", true, None),
    ("scheduler", "schedulerEnabled", true, None),
];

const PUBLIC_DISPATCH_EVIDENCE_FIELDS: &[&str] = &[
    "model",
    "logical_model",
    "provider_id",
    "protocol",
    "responses_profile",
    "latency_ms",
    "ttft_ms",
    "stream_started_at_unix_ns",
    "first_content_at_unix_ns",
    "stream_completed_at_unix_ns",
    "attempt",
    "429_retries",
    "ttft_measurement",
    "upstream_429_retries",
    "slot_wait_cycles",
    "queue_wait_ms",
    "queue_wait_measurement",
];

const TERMINAL_DIAG_FIELDS: &[&str] = &[
    "state",
    "provider_finish_reason",
    "finish_seen",
    "done_seen",
    "malformed_frames",
    "transport_bytes",
    "sse_events",
    "content_chars",
    "reasoning_chars",
    "tool_calls",
    "tool_argument_chars",
];

pub fn tools_all() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("searchMode".into(), Value::String("multi".into()));
    m.insert("fetchEnabled".into(), Value::Bool(true));
    m.insert("memoryEnabled".into(), Value::Bool(true));
    m.insert("mcpEnabled".into(), Value::Bool(true));
    m.insert("codeExecEnabled".into(), Value::Bool(false));
    m.insert("imageGenEnabled".into(), Value::Bool(false));
    m.insert("humanGuidanceEnabled".into(), Value::Bool(false));
    m.insert("schedulerEnabled".into(), Value::Bool(false));
    m
}

pub fn tools_none() -> Map<String, Value> {
    let mut m = Map::new();
    for &(_, key, _, str_val) in TOOL_TAG_ENTRIES {
        if str_val.is_some() {
            m.insert(key.into(), Value::String("off".into()));
        } else {
            m.insert(key.into(), Value::Bool(false));
        }
    }
    m
}

fn lookup_tool_tag(tag: &str) -> Option<(&'static str, Value)> {
    for &(t, key, bval, sval) in TOOL_TAG_ENTRIES {
        if t == tag {
            let v = match sval {
                Some(s) => Value::String(s.to_owned()),
                None => Value::Bool(bval),
            };
            return Some((key, v));
        }
    }
    None
}

fn py_str_item(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn py_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn resolve_tool_selection(
    tools: &Value,
    py_type_name: Option<&str>,
) -> Result<Map<String, Value>, CoreError> {
    let raw_items: Vec<String> = match tools {
        Value::String(s) => vec![s.clone()],
        Value::Array(arr) => arr.iter().map(py_str_item).collect(),
        _ => {
            let tname = py_type_name.unwrap_or_else(|| crate::events::json_py_type_name(tools));
            return Err(CoreError::typed(
                "ToolSelectionError",
                format!("tools must be \"*\", \"none\", a tag or a list of tags, not {tname}"),
            ));
        }
    };

    let tags: Vec<String> = raw_items
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let has_every = tags.iter().any(|t| t == "*" || t == "all");
    let has_none = tags.iter().any(|t| t == "none");
    if has_every && has_none {
        return Err(CoreError::typed(
            "ToolSelectionError",
            "tools cannot select both \"*\" and \"none\"",
        ));
    }

    let unknown: Vec<String> = tags
        .iter()
        .filter(|t| lookup_tool_tag(t).is_none() && *t != "*" && *t != "all" && *t != "none")
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let mut known: Vec<&str> = TOOL_TAG_ENTRIES.iter().map(|e| e.0).collect();
        known.sort_unstable();
        let unknown_reprs: Vec<String> = unknown.iter().map(|u| py_repr_str(u)).collect();
        return Err(CoreError::typed(
            "ToolSelectionError",
            format!(
                "unknown tool tag(s) {}; known: {}, \"*\" or \"none\"",
                unknown_reprs.join(", "),
                known.join(", ")
            ),
        ));
    }

    let mut selected = if has_every {
        tools_all()
    } else if tags.is_empty() || has_none {
        tools_none()
    } else {
        Map::new()
    };
    for tag in &tags {
        if let Some((key, val)) = lookup_tool_tag(tag) {
            selected.insert(key.to_owned(), val);
        }
    }
    Ok(selected)
}

pub fn build_agent_config(
    model_id: &str,
    raw_config: Option<&Map<String, Value>>,
    capabilities_legacy: Option<&Map<String, Value>>,
    tools_type_name: Option<&str>,
) -> Result<Map<String, Value>, CoreError> {
    let mut config = Map::new();
    config.insert("model".into(), Value::String(model_id.trim().to_owned()));

    let mut merged = Map::new();
    if let Some(leg) = capabilities_legacy {
        for (k, v) in leg {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(raw) = raw_config {
        for (k, v) in raw {
            merged.insert(k.clone(), v.clone());
        }
    }

    if let Some(tools_val) = merged.shift_remove("tools") {
        if let Some(obj) = tools_val.as_object() {
            config.insert("tools".into(), Value::Object(obj.clone()));
        } else if !tools_val.is_null() {
            let sel = resolve_tool_selection(&tools_val, tools_type_name)?;
            for (k, v) in sel {
                config.insert(k, v);
            }
        }
    }

    // Apply aliases in the exact deterministic order of Python `_alias_setters()`.
    if let Some(val) = merged.shift_remove("thinking") {
        if let Some(s) = val.as_str() {
            let lower = s.to_lowercase();
            if THINKING_DEPTHS.contains(&lower.as_str()) {
                config.insert("thinkingEnabled".into(), Value::Bool(true));
                config.insert("thinkingDepth".into(), Value::String(lower));
            }
        } else if let Some(b) = val.as_bool() {
            config.insert("thinkingEnabled".into(), Value::Bool(b));
        }
    }
    if let Some(val) = merged.shift_remove("search") {
        if let Some(s) = val.as_str() {
            let lower = s.to_lowercase();
            if lower == "off" || lower == "multi" {
                config.insert("searchMode".into(), Value::String(lower));
            }
        } else if val == Value::Bool(false) {
            config.insert("searchMode".into(), Value::String("off".into()));
        } else if val == Value::Bool(true) {
            config.insert("searchMode".into(), Value::String("multi".into()));
        }
    }
    for (alias, target) in [
        ("memory", "memoryEnabled"),
        ("preferences", "preferencesEnabled"),
        ("mcp", "mcpEnabled"),
        ("browser", "browserEnabled"),
        ("desktop", "desktopEnabled"),
        ("code_exec", "codeExecEnabled"),
        ("image_gen", "imageGenEnabled"),
        ("human_guidance", "humanGuidanceEnabled"),
        ("scheduler", "schedulerEnabled"),
    ] {
        if let Some(val) = merged.shift_remove(alias) {
            config.insert(target.into(), Value::Bool(py_truthy(&val)));
        }
    }
    if let Some(val) = merged.shift_remove("project") {
        if py_truthy(&val) {
            config.insert("projectPath".into(), Value::String(py_str_item(&val)));
        }
    }
    for (alias, target) in [
        ("max_tokens", "maxTokens"),
        ("temperature", "temperature"),
        ("plugins", "plugins"),
    ] {
        if let Some(val) = merged.shift_remove(alias) {
            config.insert(target.into(), val);
        }
    }

    for (k, v) in merged {
        config.insert(k, v);
    }

    apply_headless_personal_defaults_in_place(&mut config);
    Ok(config)
}

pub fn apply_storage_free_runtime_policy(config: &Map<String, Value>) -> Map<String, Value> {
    let mut out = config.clone();
    out.insert("_storageFreeRuntime".into(), Value::Bool(true));
    out.insert("memoryEnabled".into(), Value::Bool(false));
    out.insert("schedulerEnabled".into(), Value::Bool(false));
    out
}

pub fn public_usage_evidence(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    let allowed: HashSet<&str> = PUBLIC_DISPATCH_EVIDENCE_FIELDS.iter().copied().collect();
    let mut result = Map::new();
    for (k, v) in obj {
        if !k.starts_with("_wire_") && k != "_dispatch" {
            result.insert(k.clone(), v.clone());
        }
    }
    if let Some(dispatch) = obj.get("_dispatch").and_then(Value::as_object) {
        let mut clean = Map::new();
        for (k, v) in dispatch {
            if allowed.contains(k.as_str()) {
                clean.insert(k.clone(), v.clone());
            }
        }
        result.insert("_dispatch".into(), Value::Object(clean));
    }
    if let Some(extra) = result
        .get("_extra_billing_rounds")
        .and_then(Value::as_array)
    {
        let cleaned: Vec<Value> = extra
            .iter()
            .map(|row| {
                if let Some(ro) = row.as_object() {
                    let mut copy = ro.clone();
                    let u = ro.get("usage").unwrap_or(&Value::Null);
                    copy.insert("usage".into(), public_usage_evidence(u));
                    Value::Object(copy)
                } else {
                    row.clone()
                }
            })
            .collect();
        result.insert("_extra_billing_rounds".into(), Value::Array(cleaned));
    }
    Value::Object(result)
}

pub fn public_api_round_evidence(value: &Value) -> Value {
    let Some(arr) = value.as_array() else {
        return Value::Array(Vec::new());
    };
    let rows: Vec<Value> = arr
        .iter()
        .map(|row| {
            if let Some(ro) = row.as_object() {
                let mut copy = ro.clone();
                let u = ro.get("usage").unwrap_or(&Value::Null);
                copy.insert("usage".into(), public_usage_evidence(u));
                Value::Object(copy)
            } else {
                json!({"invalidRound": true})
            }
        })
        .collect();
    Value::Array(rows)
}

pub fn public_compaction_usage_evidence(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    let mut result = obj.clone();
    if let Some(calls) = obj.get("calls").and_then(Value::as_array) {
        let cleaned: Vec<Value> = calls
            .iter()
            .map(|row| {
                if let Some(ro) = row.as_object() {
                    let mut copy = ro.clone();
                    let u = ro.get("usage").unwrap_or(&Value::Null);
                    copy.insert("usage".into(), public_usage_evidence(u));
                    Value::Object(copy)
                } else {
                    row.clone()
                }
            })
            .collect();
        result.insert("calls".into(), Value::Array(cleaned));
    }
    Value::Object(result)
}

pub fn project_agent_event_evidence(event: &Value) -> Value {
    let Some(obj) = event.as_object() else {
        return Value::Object(Map::new());
    };
    let mut result = obj.clone();
    if let Some(u) = result.get("usage") {
        if u.is_object() {
            let cleaned = public_usage_evidence(u);
            result.insert("usage".into(), cleaned);
        }
    }
    if let Some(r) = result.get("apiRounds") {
        if r.is_array() {
            let cleaned = public_api_round_evidence(r);
            result.insert("apiRounds".into(), cleaned);
        }
    }
    Value::Object(result)
}

/// Mirror of `lib/logging_pkg/log_record_values.py::bound_text`.
pub fn bound_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(128);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    let marker_reserve = format!("\n… <log policy omitted {} chars> …\n", chars.len());
    let reserve_chars = marker_reserve.chars().count();
    let available = limit.saturating_sub(reserve_chars).max(32);
    let head = ((available as f64) * 0.62) as usize;
    let tail = available - head;
    let head_text: String = chars[..head.min(chars.len())].iter().collect();
    let tail_start = chars.len().saturating_sub(tail);
    let tail_text: String = chars[tail_start..].iter().collect();
    let omitted = chars
        .len()
        .saturating_sub(head_text.chars().count())
        .saturating_sub(tail_text.chars().count());
    let marker = format!("\n… <log policy omitted {omitted} chars> …\n");
    format!("{head_text}{marker}{tail_text}")
}

#[allow(clippy::too_many_arguments)]
pub fn project_agent_result(
    task: &Map<String, Value>,
    model: &str,
    run_id: &str,
    created: i64,
    finish_reason: &Value,
    byo_provider_id: &str,
    provider_id: &str,
) -> Map<String, Value> {
    let rounds = task
        .get("toolRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let last_round = rounds.last().and_then(Value::as_object);

    let mut result = Map::new();
    result.insert("id".into(), Value::String(run_id.to_owned()));
    result.insert("object".into(), Value::String("agent.run".into()));
    result.insert("created".into(), Value::Number(created.into()));
    result.insert("model".into(), Value::String(model.to_owned()));
    result.insert(
        "task_id".into(),
        task.get("id").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "status".into(),
        task.get("status").cloned().unwrap_or(Value::Null),
    );
    result.insert("finish_reason".into(), finish_reason.clone());
    result.insert(
        "content".into(),
        task.get("content")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    result.insert(
        "thinking".into(),
        task.get("thinking")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    result.insert(
        "usage".into(),
        task.get("usage")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
    );
    result.insert("n_tool_rounds".into(), Value::Number(rounds.len().into()));

    if let Some(ss) = task.get("streamState").filter(|v| py_truthy(v)) {
        result.insert("stream_state".into(), ss.clone());
    }

    let mut diagnostics = Vec::new();
    if let Some(api_rounds) = task.get("apiRounds").and_then(Value::as_array) {
        let start = api_rounds.len().saturating_sub(16);
        for row in &api_rounds[start..] {
            let Some(ro) = row.as_object() else {
                continue;
            };
            let usage = ro.get("usage").and_then(Value::as_object);
            let terminal = usage
                .and_then(|u| u.get("_stream_terminal"))
                .and_then(Value::as_object);
            let Some(term) = terminal else {
                continue;
            };
            let mut receipt = Map::new();
            for &key in TERMINAL_DIAG_FIELDS {
                if let Some(val) = term.get(key) {
                    match val {
                        Value::String(s) => {
                            receipt.insert(key.into(), Value::String(bound_text(s, 160)));
                        }
                        Value::Null | Value::Bool(_) | Value::Number(_) => {
                            receipt.insert(key.into(), val.clone());
                        }
                        _ => {}
                    }
                }
            }
            let round_val = match ro.get("round") {
                Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Value::Number(n.clone()),
                Some(Value::Bool(b)) => Value::Bool(*b),
                other => {
                    let s = other
                        .filter(|v| py_truthy(v))
                        .map(py_str_item)
                        .unwrap_or_default();
                    Value::String(bound_text(&s, 64))
                }
            };
            receipt.insert("round".into(), round_val);
            let trace_raw = usage
                .and_then(|u| u.get("trace_id"))
                .filter(|v| py_truthy(v))
                .map(py_str_item)
                .unwrap_or_default();
            receipt.insert(
                "trace_id".into(),
                Value::String(bound_text(&trace_raw, 160)),
            );
            diagnostics.push(Value::Object(receipt));
        }
    }
    if !diagnostics.is_empty() {
        result.insert("stream_diagnostics".into(), Value::Array(diagnostics));
    }

    if let Some(cu) = task.get("compactionUsage").filter(|v| py_truthy(v)) {
        result.insert("compaction_usage".into(), cu.clone());
    }
    if let Some(lr) = last_round {
        if let Some(tcs) = lr.get("tool_calls").filter(|v| py_truthy(v)) {
            result.insert("tool_calls".into(), tcs.clone());
        }
    }
    if let Some(err) = task.get("error").filter(|v| py_truthy(v)) {
        result.insert("error".into(), err.clone());
    }
    let public_provider_id = if !provider_id.is_empty() {
        provider_id
    } else {
        byo_provider_id
    };
    if !public_provider_id.is_empty() {
        result.insert(
            "provider_id".into(),
            Value::String(public_provider_id.to_owned()),
        );
    }
    result
}

pub fn project_agent_evidence(
    task: &Map<String, Value>,
    model: &str,
    requested_id: &str,
    provider_id: &str,
    usage_accounting: Value,
    orchestration_decisions: Value,
) -> Value {
    let config = task.get("config").and_then(Value::as_object);
    let schemas = config
        .and_then(|c| c.get("_explicitToolSchemas").and_then(Value::as_array))
        .or_else(|| config.and_then(|c| c.get("_customToolSchemas").and_then(Value::as_array)))
        .cloned()
        .unwrap_or_default();
    let content = task
        .get("content")
        .filter(|v| py_truthy(v))
        .map(py_str_item)
        .unwrap_or_default();
    let content_sha = hex::encode(Sha256::digest(content.as_bytes()));
    let char_count = content.chars().count();

    let req_id = if !requested_id.is_empty() {
        requested_id.to_owned()
    } else {
        task.get("_requestId")
            .filter(|v| py_truthy(v))
            .map(py_str_item)
            .unwrap_or_default()
    };
    let resolved_model = if !model.is_empty() {
        model.to_owned()
    } else {
        task.get("model")
            .filter(|v| py_truthy(v))
            .map(py_str_item)
            .or_else(|| {
                config
                    .and_then(|c| c.get("model"))
                    .filter(|v| py_truthy(v))
                    .map(py_str_item)
            })
            .unwrap_or_default()
    };
    let to_ms = |k: &str| -> i64 {
        let secs = task
            .get(k)
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_i64().map(|i| i as f64))
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
            .unwrap_or(0.0);
        (secs * 1000.0) as i64
    };
    let tail64 = |k: &str| -> Value {
        let arr = task
            .get(k)
            .and_then(Value::as_array)
            .map(|a| {
                let start = a.len().saturating_sub(64);
                a[start..].to_vec()
            })
            .unwrap_or_default();
        Value::Array(arr)
    };
    let default_usage = Value::Object(Map::new());
    let default_rounds = Value::Array(Vec::new());
    let custom_mode = config
        .and_then(|c| c.get("_customToolsMode"))
        .filter(|v| py_truthy(v))
        .map(py_str_item)
        .unwrap_or_else(|| "augment".to_owned());

    json!({
        "contractVersion": AGENT_EVIDENCE_VERSION,
        "requestId": req_id,
        "taskId": task.get("id").filter(|v| py_truthy(v)).map(py_str_item).unwrap_or_default(),
        "model": resolved_model,
        "providerId": provider_id,
        "status": task.get("status").filter(|v| py_truthy(v)).map(py_str_item).unwrap_or_default(),
        "finishReason": task.get("finishReason").filter(|v| py_truthy(v)).map(py_str_item).unwrap_or_default(),
        "createdAtUnixMs": to_ms("created_at"),
        "finishedAtUnixMs": to_ms("finished_at"),
        "usage": public_usage_evidence(task.get("usage").filter(|v| py_truthy(v)).unwrap_or(&default_usage)),
        "usageAccounting": usage_accounting,
        "apiRounds": public_api_round_evidence(task.get("apiRounds").filter(|v| py_truthy(v)).unwrap_or(&default_rounds)),
        "contextTelemetryRounds": task.get("_contextTelemetryRounds").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::Array(Vec::new())),
        "contextCompactionEvents": task.get("_contextCompactionEvents").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::Array(Vec::new())),
        "compactionUsage": public_compaction_usage_evidence(task.get("compactionUsage").filter(|v| py_truthy(v)).unwrap_or(&default_usage)),
        "toolProgressAudit": tail64("_toolLoopBreakerAudit"),
        "toolExposureTelemetry": task.get("_toolExposureTelemetry").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::Object(Map::new())),
        "toolSchemas": schemas,
        "customToolsMode": custom_mode,
        "programRuns": tail64("programRuns"),
        "orchestrationDecisions": orchestration_decisions,
        "output": {
            "content": content,
            "charCount": char_count,
            "sha256": content_sha,
        },
    })
}

/// Export canonical `run_contract` constants in one bootstrap call.
pub fn run_contract_constants() -> Value {
    let mut tag_map = Map::new();
    for &(tag, key, bval, sval) in TOOL_TAG_ENTRIES {
        let val = match sval {
            Some(s) => Value::String(s.to_owned()),
            None => Value::Bool(bval),
        };
        tag_map.insert(tag.to_owned(), json!([key, val]));
    }
    json!({
        "AGENT_EVIDENCE_VERSION": AGENT_EVIDENCE_VERSION,
        "THINKING_DEPTHS": THINKING_DEPTHS,
        "TOOL_TAG_MAP": Value::Object(tag_map),
        "TOOLS_ALL": Value::Object(tools_all()),
        "TOOLS_NONE": Value::Object(tools_none()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_tool_selection_least_privilege() {
        let all = resolve_tool_selection(&Value::String("*".into()), None).unwrap();
        assert_eq!(all.get("searchMode"), Some(&Value::String("multi".into())));
        assert_eq!(all.get("codeExecEnabled"), Some(&Value::Bool(false)));

        let none = resolve_tool_selection(&Value::String("none".into()), None).unwrap();
        assert_eq!(none.get("searchMode"), Some(&Value::String("off".into())));
        assert_eq!(none.get("fetchEnabled"), Some(&Value::Bool(false)));

        let err = resolve_tool_selection(&json!(["*", "none"]), None).unwrap_err();
        assert_eq!(err.error_type, "ToolSelectionError");
    }

    #[test]
    fn scrubs_wire_routing_and_dispatch_secrets() {
        let ev = json!({
            "type": "done",
            "usage": {
                "prompt_tokens": 10,
                "_wire_routing": {"url": "https://secret"},
                "_dispatch": {"model": "m1", "api_key_tail": "secret"}
            }
        });
        let proj = project_agent_event_evidence(&ev);
        let usage = proj["usage"].as_object().unwrap();
        assert!(!usage.contains_key("_wire_routing"));
        let disp = usage["_dispatch"].as_object().unwrap();
        assert_eq!(disp.get("model"), Some(&json!("m1")));
        assert!(!disp.contains_key("api_key_tail"));
    }
}
