//! Pure-Rust model configuration resolution, chat mode defaults, continue tool-history
//! validation/builder, model continuation policy/drift/portable projection, and durable
//! chat replay shaping.
//!
//! Direct port of `lib/tasks_pkg/chat_mode.py`,
//! `lib/tasks_pkg/message_builder/_tool_history.py`,
//! `lib/tasks_pkg/model_config.py`, `lib/tasks_pkg/model_replay.py`, and
//! pure shaping logic in `lib/tasks_pkg/durable_chat_replay.py`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::request_inspector::canonical_json;

const MAX_REPLAY_ID_CHARS: usize = 512;
const MAX_REPLAY_TOOL_NAME_CHARS: usize = 512;
const MODEL_REPLAY_VERSION: i64 = 1;
const UNSERIALIZABLE_MARKER: &str = "__tofu_unserializable__";

const POLICY_FIELDS: &[&str] = &[
    "model",
    "provider_id",
    "providerId",
    "preset",
    "thinkingDepth",
    "modelRef",
    "preferredProviderId",
    "routing",
    "autopilot",
    "systemPrompt",
    "systemPromptMode",
    "systemPromptBlocks",
    "responseFormat",
    "projectPath",
    "projectEnabled",
    "memoryEnabled",
    "searchEnabled",
    "grantedToolPermissions",
    "tools",
    "enabledTools",
    "disabledTools",
    "mcpServers",
    "programmaticTools",
    "multiAgent",
    "contextExperimentFlags",
    "chatMode",
    "interactionMode",
    "thinkingEnabled",
    "defaultThinkingDepth",
    "searchMode",
    "fetchEnabled",
    "codeExecEnabled",
    "browserEnabled",
    "desktopEnabled",
    "imageGenEnabled",
    "humanGuidanceEnabled",
    "schedulerEnabled",
    "_explicitToolSchemas",
    "_principalContext",
];

pub const ROUTE_FIELDS: &[&str] = &[
    "model",
    "provider_id",
    "providerId",
    "preset",
    "thinkingDepth",
    "modelRef",
    "preferredProviderId",
    "routing",
];

const PORTABLE_DRIFT_FIELDS: &[&str] = &[
    "model",
    "provider_id",
    "providerId",
    "preset",
    "thinkingDepth",
    "modelRef",
    "preferredProviderId",
    "routing",
    "thinkingEnabled",
    "defaultThinkingDepth",
];

const PROVIDER_CONTINUATION_FIELDS: &[&str] = &[
    "reasoning_content",
    "reasoning",
    "thinking",
    "thinking_signature",
    "reasoning_details",
    "_responses_items",
    "_responsesOutputItems",
    "_anthropic_content_blocks",
    "_reasoning_continuity",
];

const PORTABLE_PRIVATE_FIELDS: &[&str] = &[
    "_isMeta",
    "_isCompactionSummary",
    "_compactionArchiveId",
    "_estimatedPromptTokens",
    "_attachmentTextChars",
    "_retainedUserHistory",
    "_retainedUserHistoryVersion",
    "_isObjectiveAnchor",
    "_isVuDirective",
    "_isVirtualUser",
    "_isInboxInject",
    "_containsHumanSteer",
    "_authoredUserText",
    "_compactionHandoff",
    "_compactionObservation",
    "_turnId",
    "_sourceActor",
    "_initiator",
    "_contextInjectionId",
    "_contextInjection",
    "_isUrlPrefetch",
    "_isLifecycleCaution",
    "_isBranchContext",
    "_isPaperToolGuidance",
    "_vuPromptVersion",
    "_replyDropped",
    "_projectMailbox",
    "_projectMessageIds",
    "_swarmMessageMailbox",
    "_swarmMessageIds",
];

const MEDIA_PRIVATE_FIELDS: &[&str] = &[
    "_modelImageSources",
    "_modelImagesPinnedFor",
    "_modelImagesPinnedOwner",
];

const PUBLIC_RESULT_METADATA_FIELDS: &[&str] = &[
    "finishReason",
    "streamState",
    "usage",
    "preset",
    "toolSummary",
    "model",
    "provider_id",
    "routeSnapshot",
    "thinkingDepth",
    "costExperiment",
    "programRuns",
    "toolOrchestrationDecisions",
    "programmaticAdoptionNudges",
    "toolRoundTripNudges",
    "todoState",
    "todoBlocked",
    "waitingOn",
    "apiRounds",
    "compactionUsage",
    "promptAdmission",
    "modifiedFiles",
    "modifiedFileList",
    "flowMode",
    "flowPhase",
    "flowIteration",
    "flowProjection",
    "turnRole",
    "emits",
    "vuMsgId",
    "autopilotRunId",
    "flowStopReason",
];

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

fn is_unserializable_marker(v: &Value) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == 1 && m.get(UNSERIALIZABLE_MARKER) == Some(&Value::Bool(true)))
}

fn contains_unserializable_marker(v: &Value) -> bool {
    if is_unserializable_marker(v) {
        return true;
    }
    match v {
        Value::Array(arr) => arr.iter().any(contains_unserializable_marker),
        Value::Object(map) => map.values().any(contains_unserializable_marker),
        _ => false,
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

fn val_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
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

pub fn sha256_canonical_digest(value: &Value) -> String {
    let canon = canonical_json(value);
    hex::encode(Sha256::digest(canon.as_bytes()))
}

// ── chat_mode.py ──

pub fn normalize_chat_mode(cfg: Option<&Value>) -> Option<&'static str> {
    let obj = cfg?.as_object()?;
    let mode = obj.get("chatMode")?.as_str()?;
    match mode.trim().to_ascii_lowercase().as_str() {
        "chat" | "air" | "pro" | "studio" => Some("chat"),
        _ => None,
    }
}

pub fn chat_mode_defaults() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("searchMode".to_string(), Value::String("multi".to_string()));
    m.insert("fetchEnabled".to_string(), Value::Bool(true));
    m.insert("codeExecEnabled".to_string(), Value::Bool(true));
    m.insert("memoryEnabled".to_string(), Value::Bool(true));
    m
}

pub fn apply_chat_mode(
    cfg: Option<&Value>,
) -> (Map<String, Value>, Option<&'static str>, Vec<String>) {
    let base = cfg.and_then(Value::as_object).cloned().unwrap_or_default();
    let mode = normalize_chat_mode(cfg);
    let Some(m) = mode else {
        return (base, None, Vec::new());
    };
    let defaults = chat_mode_defaults();
    let mut changed = Vec::new();
    for (k, v) in &defaults {
        if base.get(k) != Some(v) {
            changed.push(k.clone());
        }
    }
    changed.sort();
    let mut effective = base;
    for (k, v) in defaults {
        effective.insert(k, v);
    }
    effective.insert("chatMode".to_string(), Value::String(m.to_string()));
    (effective, Some(m), changed)
}

// ── model_config.py ──

pub fn resolve_max_output_tokens(cfg: &Value) -> i64 {
    match as_strict_int(cfg.get("maxTokens")) {
        Some(v) if v > 0 => v,
        _ => 128_000,
    }
}

pub fn has_ultrathink_keyword(text: &str) -> bool {
    let re = Regex::new(r"(?i)\bultrathink\b").expect("valid ultrathink regex");
    re.is_match(text)
}

pub fn extract_latest_user_text(cfg: &Value) -> String {
    let Some(messages) = cfg.get("messages").and_then(Value::as_array) else {
        return String::new();
    };
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        match msg.get("content") {
            Some(Value::String(s)) => return s.clone(),
            Some(Value::Array(arr)) => {
                let parts: Vec<String> = arr
                    .iter()
                    .filter_map(|b| {
                        let bo = b.as_object()?;
                        if bo.get("type").and_then(Value::as_str) == Some("text") {
                            Some(val_str_or_empty(bo.get("text")))
                        } else {
                            None
                        }
                    })
                    .collect();
                return parts.join(" ");
            }
            _ => {}
        }
    }
    String::new()
}

pub fn resolve_model_config(
    raw_cfg: &Value,
    defaults: &Value,
    remote_worktree_active: bool,
    plan_mode: bool,
) -> Value {
    let (cfg_map, chat_mode, _) = apply_chat_mode(Some(raw_cfg));
    let cfg = Value::Object(cfg_map);
    let default_llm = val_str_or_empty(defaults.get("LLM_MODEL"));
    let mut model = match cfg.get("model") {
        Some(v) => v.clone(),
        None => Value::String(default_llm),
    };
    let max_tokens = resolve_max_output_tokens(&cfg);
    let temperature = cfg
        .get("temperature")
        .cloned()
        .unwrap_or_else(|| json!(1.0));
    let mut thinking_enabled;
    let search_mode = cfg
        .get("searchMode")
        .cloned()
        .unwrap_or_else(|| Value::String("multi".to_string()));
    let response_format = cfg.get("responseFormat").cloned().unwrap_or(Value::Null);
    let mut thinking_depth = cfg
        .get("thinkingDepth")
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let default_depth = cfg
        .get("defaultThinkingDepth")
        .cloned()
        .unwrap_or_else(|| Value::String("off".to_string()));

    let preset_raw = cfg
        .get("preset")
        .filter(|v| is_truthy(Some(v)))
        .or_else(|| cfg.get("effort"))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let preset_str = val_str_or_empty(Some(&preset_raw));

    let qwen_model = {
        let q = val_str_or_empty(defaults.get("QWEN_MODEL"));
        if q.is_empty() {
            "qwen3.6-plus".to_string()
        } else {
            q
        }
    };
    let legacy_resolved: Option<String> = match preset_str.as_str() {
        "low" | "qwen" => Some(qwen_model),
        "gemini" => Some(val_str_or_empty(defaults.get("GEMINI_MODEL"))),
        "gemini_flash" => Some(val_str_or_empty(defaults.get("GEMINI_FLASH_PREVIEW_MODEL"))),
        "minimax" => Some(val_str_or_empty(defaults.get("MINIMAX_MODEL"))),
        "doubao" => Some(val_str_or_empty(defaults.get("DOUBAO_MODEL"))),
        _ => None,
    };

    if let Some(resolved) = legacy_resolved {
        if !resolved.is_empty() {
            model = Value::String(resolved);
        }
        thinking_enabled = Value::Bool(true);
    } else if matches!(
        preset_str.as_str(),
        "opus" | "medium" | "high" | "xhigh" | "max"
    ) {
        thinking_enabled = Value::Bool(true);
        if matches!(preset_str.as_str(), "medium" | "high" | "xhigh" | "max") {
            thinking_depth = Value::String(preset_str.clone());
        }
        if !is_truthy(Some(&thinking_depth)) {
            thinking_depth = default_depth;
        }
    } else {
        if is_truthy(Some(&preset_raw)) {
            model = preset_raw;
        }
        thinking_enabled = cfg.get("thinkingEnabled").cloned().unwrap_or(Value::Null);
    }

    let preset = model.clone();

    let user_text = extract_latest_user_text(&cfg);
    let ultrathink_triggered = !user_text.is_empty() && has_ultrathink_keyword(&user_text);
    if ultrathink_triggered {
        thinking_enabled = Value::Bool(true);
        thinking_depth = Value::String("max".to_string());
    }

    if thinking_enabled == Value::Bool(true) && !is_truthy(Some(&thinking_depth)) {
        thinking_depth = cfg
            .get("defaultThinkingDepth")
            .filter(|v| is_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String("enabled".to_string()));
    }

    let search_enabled = matches!(search_mode.as_str(), Some("single" | "multi"));
    let fetch_enabled = cfg
        .get("fetchEnabled")
        .cloned()
        .unwrap_or(Value::Bool(true));
    let project_path = cfg
        .get("projectPath")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let project_enabled = is_truthy(Some(&project_path)) || remote_worktree_active;
    let memory_enabled = cfg
        .get("memoryEnabled")
        .cloned()
        .unwrap_or(Value::Bool(true));
    let code_exec_enabled = cfg
        .get("codeExecEnabled")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let browser_enabled = cfg
        .get("browserEnabled")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let desktop_enabled = cfg
        .get("desktopEnabled")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let image_gen_enabled = cfg
        .get("imageGenEnabled")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let mut human_guidance_enabled = cfg
        .get("humanGuidanceEnabled")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let scheduler_enabled = cfg
        .get("schedulerEnabled")
        .cloned()
        .unwrap_or(Value::Bool(false));
    if plan_mode {
        human_guidance_enabled = Value::Bool(true);
    }

    json!({
        "config": {
            "model": model,
            "chat_mode": chat_mode.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
            "plan_mode": plan_mode,
            "lean": false,
            "thinking_enabled": thinking_enabled,
            "thinking_depth": thinking_depth,
            "preset": preset,
            "max_tokens": max_tokens,
            "temperature": temperature,
            "response_format": response_format,
            "search_mode": search_mode,
            "search_enabled": search_enabled,
            "fetch_enabled": fetch_enabled,
            "project_path": project_path,
            "project_enabled": project_enabled,
            "code_exec_enabled": code_exec_enabled,
            "memory_enabled": memory_enabled,
            "browser_enabled": browser_enabled,
            "desktop_enabled": desktop_enabled,
            "image_gen_enabled": image_gen_enabled,
            "human_guidance_enabled": human_guidance_enabled,
            "scheduler_enabled": scheduler_enabled,
        },
        "ultrathink_triggered": ultrathink_triggered,
    })
}

// ── message_builder/_tool_history.py ──

fn normalize_tool_caller(val: Option<&Value>) -> Result<Option<Map<String, Value>>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(obj) = v.as_object() else {
        return Err("caller must be an object".to_string());
    };
    let caller_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let identity_field = match caller_type {
        "program" => "caller_id",
        "multi_agent" => "agent_name",
        _ => return Err("caller.type must be program or multi_agent".to_string()),
    };
    let Some(identity_raw) = obj.get(identity_field).and_then(Value::as_str) else {
        return Err(format!("caller.{identity_field} must be non-empty text"));
    };
    let identity = identity_raw.trim();
    if identity.is_empty() {
        return Err(format!("caller.{identity_field} must be non-empty text"));
    }
    if identity.chars().count() > MAX_REPLAY_ID_CHARS {
        return Err(format!(
            "caller.{identity_field} exceeds {MAX_REPLAY_ID_CHARS} characters"
        ));
    }
    let mut normalized = Map::new();
    normalized.insert("type".to_string(), Value::String(caller_type.to_string()));
    normalized.insert(
        identity_field.to_string(),
        Value::String(identity.to_string()),
    );
    Ok(Some(normalized))
}

fn tool_caller_authority(caller: &Map<String, Value>) -> (String, String) {
    if caller.get("type").and_then(Value::as_str) == Some("program") {
        (
            "program".to_string(),
            val_str_or_empty(caller.get("caller_id")),
        )
    } else {
        (
            "multi_agent".to_string(),
            val_str_or_empty(caller.get("agent_name")),
        )
    }
}

fn normalize_replay_tool_arguments(value: Option<&Value>) -> (Option<String>, bool) {
    match value {
        None | Some(Value::Null) => (Some("{}".to_string()), true),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(_)) => (Some(s.clone()), false),
            _ => (Some("{}".to_string()), true),
        },
        Some(Value::Object(_)) => {
            if contains_unserializable_marker(value.unwrap()) {
                (None, false)
            } else {
                (Some(canonical_json(value.unwrap())), false)
            }
        }
        _ => (None, false),
    }
}

fn protocol_err(msg: String) -> RpcError {
    RpcError::custom("ContinueToolHistoryProtocolError", msg)
}

pub fn prepare_tool_history(
    tool_history: &Value,
    model: &str,
    wants_thinking_block: bool,
    wants_reasoning: bool,
    wants_thought_sig: bool,
) -> RpcResult<Value> {
    if tool_history.is_null() {
        return Ok(json!({
            "model": model,
            "messages": [],
            "injected_calls": 0,
            "injected_rounds": 0,
            "thinking_blocks_attached": 0,
            "thought_signatures_attached": 0,
            "warnings": [],
        }));
    }
    let Some(rounds) = tool_history.as_array() else {
        let type_name = match tool_history {
            Value::Bool(_) => "bool",
            Value::Number(_) => "int",
            Value::String(_) => "str",
            Value::Object(_) => "dict",
            _ => "object",
        };
        return Err(protocol_err(format!(
            "toolHistory must be a list, got {type_name}"
        )));
    };
    if rounds.is_empty() {
        return Ok(json!({
            "model": model,
            "messages": [],
            "injected_calls": 0,
            "injected_rounds": 0,
            "thinking_blocks_attached": 0,
            "thought_signatures_attached": 0,
            "warnings": [],
        }));
    }

    let mut injected_msgs: Vec<Value> = Vec::new();
    let mut injected_rounds = 0i64;
    let mut injected_calls = 0i64;
    let mut thinking_blocks_attached = 0i64;
    let mut thought_sigs_attached = 0i64;
    let mut warnings: Vec<String> = Vec::new();

    for (round_pos, th_round) in rounds.iter().enumerate() {
        let Some(r_obj) = th_round.as_object() else {
            return Err(protocol_err(format!(
                "toolHistory[{round_pos}] must be an object"
            )));
        };
        for &text_field in &["assistantContent", "thinking", "thinkingSignature"] {
            if let Some(v) = r_obj.get(text_field) {
                if !v.is_null() && !v.is_string() {
                    return Err(protocol_err(format!(
                        "toolHistory[{round_pos}].{text_field} must be a string"
                    )));
                }
            }
        }
        let default_empty = Value::Array(Vec::new());
        let raw_tc = r_obj.get("toolCalls").unwrap_or(&default_empty);
        let raw_tr = r_obj.get("toolResults").unwrap_or(&default_empty);
        let (Some(tc_list), Some(tr_list)) = (raw_tc.as_array(), raw_tr.as_array()) else {
            return Err(protocol_err(format!(
                "toolHistory[{round_pos}] calls/results must be lists"
            )));
        };
        if tc_list.is_empty() {
            if !tr_list.is_empty() {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}] has results without calls"
                )));
            }
            continue;
        }

        let mut tr_by_id: HashMap<String, VecDeque<&Map<String, Value>>> = HashMap::new();
        for (res_pos, tr_entry) in tr_list.iter().enumerate() {
            let Some(tr_obj) = tr_entry.as_object() else {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolResults[{res_pos}] must be an object"
                )));
            };
            let result_id = tr_obj.get("tool_call_id").and_then(Value::as_str);
            let Some(rid) = result_id else {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolResults[{res_pos}] has invalid identity"
                )));
            };
            if rid.is_empty() || rid.chars().count() > MAX_REPLAY_ID_CHARS {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolResults[{res_pos}] has invalid identity"
                )));
            }
            tr_by_id
                .entry(rid.to_string())
                .or_default()
                .push_back(tr_obj);
        }

        struct Retained<'a> {
            tc: &'a Map<String, Value>,
            caller: Option<Map<String, Value>>,
            args_text: String,
            args_repaired: bool,
            result_content: String,
        }
        let mut retained: Vec<Retained<'_>> = Vec::with_capacity(tc_list.len());

        for (call_pos, tc) in tc_list.iter().enumerate() {
            let Some(tc_obj) = tc.as_object() else {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolCalls[{call_pos}] must be an object"
                )));
            };
            let tc_id_opt = tc_obj.get("id").and_then(Value::as_str);
            let matching_result = tc_id_opt
                .and_then(|id| tr_by_id.get_mut(id))
                .and_then(VecDeque::pop_front);

            let tool_name_opt = tc_obj.get("name").and_then(Value::as_str);
            let valid_id = tc_id_opt
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= MAX_REPLAY_ID_CHARS);
            let valid_name = tool_name_opt
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= MAX_REPLAY_TOOL_NAME_CHARS);
            if !valid_id || !valid_name {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolCalls[{call_pos}] has invalid identity or name"
                )));
            }
            let Some(matched) = matching_result else {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolCalls[{call_pos}] has no occurrence-matched result"
                )));
            };

            if let Some(extra) = tc_obj.get("extraContent") {
                if !extra.is_null() && (!extra.is_object() || contains_unserializable_marker(extra))
                {
                    return Err(protocol_err(format!(
                        "toolHistory[{round_pos}].toolCalls[{call_pos}] has invalid extraContent"
                    )));
                }
            }

            let call_caller = normalize_tool_caller(tc_obj.get("caller")).map_err(|_| {
                protocol_err(format!(
                    "toolHistory[{round_pos}].toolCalls[{call_pos}] has invalid caller authority"
                ))
            })?;
            let result_caller = normalize_tool_caller(matched.get("caller")).map_err(|_| {
                protocol_err(format!(
                    "toolHistory[{round_pos}].toolCalls[{call_pos}] has invalid caller authority"
                ))
            })?;
            if let (Some(cc), Some(rc)) = (&call_caller, &result_caller) {
                if tool_caller_authority(cc) != tool_caller_authority(rc) {
                    return Err(protocol_err(format!(
                        "toolHistory[{round_pos}].toolCalls[{call_pos}] caller authorities disagree"
                    )));
                }
            }

            let (args_opt, args_repaired) =
                normalize_replay_tool_arguments(tc_obj.get("arguments"));
            let Some(args_text) = args_opt else {
                return Err(protocol_err(format!(
                    "toolHistory[{round_pos}].toolCalls[{call_pos}] has invalid arguments"
                )));
            };

            let result_content = match matched.get("content") {
                None | Some(Value::Null) => {
                    return Err(protocol_err(format!(
                        "toolHistory[{round_pos}].toolResults has a missing result for call position {call_pos}"
                    )));
                }
                Some(Value::String(s)) => s.clone(),
                Some(other) => {
                    if contains_unserializable_marker(other) {
                        return Err(protocol_err(format!(
                            "toolHistory[{round_pos}].toolResults has an unserializable result for call position {call_pos}"
                        )));
                    }
                    canonical_json(other)
                }
            };

            retained.push(Retained {
                tc: tc_obj,
                caller: call_caller.or(result_caller),
                args_text,
                args_repaired,
                result_content,
            });
        }

        let unmatched: usize = tr_by_id.values().map(VecDeque::len).sum();
        if unmatched > 0 {
            return Err(protocol_err(format!(
                "toolHistory[{round_pos}] has {unmatched} unmatched result occurrence(s)"
            )));
        }
        if retained.is_empty() {
            continue;
        }

        let mut built_tool_calls: Vec<Value> = Vec::with_capacity(retained.len());
        let mut built_tool_results: Vec<Value> = Vec::with_capacity(retained.len());

        for item in &retained {
            let mut args_str = item.args_text.clone();
            let tc_name = item.tc.get("name").and_then(Value::as_str).unwrap_or("?");
            let tc_id = item.tc.get("id").and_then(Value::as_str).unwrap_or("");
            if item.args_repaired {
                warnings.push(format!(
                    "Replaying tool_call {tc_name} with sanitized arguments (original was malformed JSON, {} chars)",
                    args_str.len()
                ));
                args_str = "{}".to_string();
            }
            let mut tc_entry = Map::new();
            tc_entry.insert("id".to_string(), Value::String(tc_id.to_string()));
            tc_entry.insert("type".to_string(), Value::String("function".to_string()));
            tc_entry.insert(
                "function".to_string(),
                json!({"name": tc_name, "arguments": args_str}),
            );
            if let Some(extra) = item.tc.get("extraContent").and_then(Value::as_object) {
                if !extra.is_empty() && wants_thought_sig {
                    tc_entry.insert("extra_content".to_string(), Value::Object(extra.clone()));
                    thought_sigs_attached += 1;
                }
            }
            if let Some(ref caller) = item.caller {
                tc_entry.insert("caller".to_string(), Value::Object(caller.clone()));
            }
            built_tool_calls.push(Value::Object(tc_entry));

            let mut tr_entry = Map::new();
            tr_entry.insert("role".to_string(), Value::String("tool".to_string()));
            tr_entry.insert("tool_call_id".to_string(), Value::String(tc_id.to_string()));
            tr_entry.insert(
                "content".to_string(),
                Value::String(item.result_content.clone()),
            );
            if let Some(ref caller) = item.caller {
                tr_entry.insert("caller".to_string(), Value::Object(caller.clone()));
            }
            built_tool_results.push(Value::Object(tr_entry));
        }

        let mut clean_assistant = Map::new();
        clean_assistant.insert("role".to_string(), Value::String("assistant".to_string()));
        clean_assistant.insert("tool_calls".to_string(), Value::Array(built_tool_calls));
        if let Some(ac) = r_obj.get("assistantContent").and_then(Value::as_str) {
            if !ac.is_empty() {
                clean_assistant.insert("content".to_string(), Value::String(ac.to_string()));
            }
        }
        let th_text = r_obj.get("thinking").and_then(Value::as_str).unwrap_or("");
        let th_sig = r_obj
            .get("thinkingSignature")
            .and_then(Value::as_str)
            .unwrap_or("");
        if wants_thinking_block && !th_text.is_empty() && !th_sig.is_empty() {
            clean_assistant.insert(
                "reasoning_content".to_string(),
                Value::String(th_text.to_string()),
            );
            clean_assistant.insert(
                "thinking_signature".to_string(),
                Value::String(th_sig.to_string()),
            );
            thinking_blocks_attached += 1;
        } else if !th_text.is_empty() && wants_reasoning {
            clean_assistant.insert(
                "reasoning_content".to_string(),
                Value::String(th_text.to_string()),
            );
            thinking_blocks_attached += 1;
        } else if wants_thinking_block && !th_text.is_empty() && th_sig.is_empty() {
            warnings.push(format!(
                "model={model} — checkpoint has {} chars of thinking but NO signature; not re-injecting",
                th_text.len()
            ));
        }

        injected_msgs.push(Value::Object(clean_assistant));
        injected_msgs.extend(built_tool_results);
        injected_rounds += 1;
        injected_calls += retained.len() as i64;
    }

    Ok(json!({
        "model": model,
        "messages": injected_msgs,
        "injected_calls": injected_calls,
        "injected_rounds": injected_rounds,
        "thinking_blocks_attached": thinking_blocks_attached,
        "thought_signatures_attached": thought_sigs_attached,
        "warnings": warnings,
    }))
}

// ── model_replay.py ──

pub fn interaction_mode(config: &Value) -> Value {
    if config.get("planMode") == Some(&Value::Bool(true)) {
        return Value::String("plan".to_string());
    }
    if config.get("delegateMode") == Some(&Value::Bool(true)) {
        return Value::String("delegate".to_string());
    }
    config
        .get("interactionMode")
        .cloned()
        .unwrap_or(Value::Null)
}

pub fn policy_fields_vec(
    config: &Value,
    tool_replay_projection_version: i64,
    normalized_context_flags: &Value,
) -> Value {
    let mut fields = Map::new();
    for &key in POLICY_FIELDS {
        fields.insert(
            key.to_string(),
            config.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    fields.insert("interactionMode".to_string(), interaction_mode(config));
    json!([
        MODEL_REPLAY_VERSION,
        tool_replay_projection_version,
        Value::Object(fields),
        normalized_context_flags,
    ])
}

pub fn effective_policy_fields(
    fields: &Map<String, Value>,
    disabled_context_blocks: &[String],
    normalized_tools_flags: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut effective = fields.clone();
    let sp = val_str_or_empty(fields.get("systemPrompt"));
    effective.insert("systemPrompt".to_string(), Value::String(sp));
    let spm = {
        let v = val_str_or_empty(fields.get("systemPromptMode"));
        if v.is_empty() {
            "append".to_string()
        } else {
            v
        }
    };
    effective.insert("systemPromptMode".to_string(), Value::String(spm));
    let mut blocks = disabled_context_blocks.to_vec();
    blocks.sort();
    effective.insert(
        "systemPromptBlocks".to_string(),
        Value::Array(blocks.into_iter().map(Value::String).collect()),
    );
    let mut mode = normalize_chat_mode(Some(&Value::Object(fields.clone())));
    if mode.is_none() {
        let defaults = chat_mode_defaults();
        if defaults.iter().all(|(k, v)| fields.get(k) == Some(v)) {
            mode = Some("chat");
        }
    }
    effective.insert(
        "chatMode".to_string(),
        mode.map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    let tools = fields.get("tools");
    if tools.is_none() || tools.is_some_and(|v| v.is_null() || v.is_object()) {
        let mut merged = tools
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(norm_tools) = normalized_tools_flags {
            for (k, v) in norm_tools {
                merged.insert(k.clone(), v.clone());
            }
        }
        effective.insert("tools".to_string(), Value::Object(merged));
    }
    effective
}

pub fn policy_witness_drift(
    cached: &Value,
    current_fields: &Value,
    current_digest: &str,
    old_effective: Option<&Map<String, Value>>,
    new_effective: Option<&Map<String, Value>>,
) -> Vec<String> {
    let Some(c_obj) = cached.as_object() else {
        return Vec::new();
    };
    let Some(fields) = c_obj.get("policyFields").and_then(Value::as_array) else {
        let cached_pol = c_obj.get("policy").and_then(Value::as_str).unwrap_or("");
        return if cached_pol != current_digest {
            vec!["policyDigest".to_string()]
        } else {
            Vec::new()
        };
    };
    if fields.len() != 4 {
        let cached_pol = c_obj.get("policy").and_then(Value::as_str).unwrap_or("");
        return if cached_pol != current_digest {
            vec!["policyDigest".to_string()]
        } else {
            Vec::new()
        };
    }
    let Some(current) = current_fields.as_array() else {
        return Vec::new();
    };
    if current.len() != 4 {
        return Vec::new();
    }
    let mut drift: Vec<String> = Vec::new();
    if fields[0] != current[0] || fields[1] != current[1] {
        drift.push("replayVersion".to_string());
    }
    if let (Some(om), Some(nm)) = (old_effective, new_effective) {
        let mut keys: BTreeSet<&String> = BTreeSet::new();
        for k in om.keys() {
            keys.insert(k);
        }
        for k in nm.keys() {
            keys.insert(k);
        }
        for key in keys {
            if om.get(key).unwrap_or(&Value::Null) != nm.get(key).unwrap_or(&Value::Null) {
                drift.push(key.clone());
            }
        }
    } else if fields[2] != current[2] {
        drift.push("policyFields".to_string());
    }
    if fields[3] != current[3] {
        drift.push("contextExperimentFlags".to_string());
    }
    drift
}

pub fn portable_drift(drift: &[String]) -> bool {
    if drift.is_empty() {
        return false;
    }
    let allowed: HashSet<&str> = PORTABLE_DRIFT_FIELDS.iter().copied().collect();
    drift.iter().all(|k| allowed.contains(k.as_str()))
}

fn content_refusal(content: &Value, keep_media: bool) -> Option<String> {
    match content {
        Value::Null | Value::String(_) => None,
        Value::Array(arr) => {
            let mut refused: BTreeSet<String> = BTreeSet::new();
            for block in arr {
                if let Some(bo) = block.as_object() {
                    let bt = bo.get("type").and_then(Value::as_str);
                    let ok = matches!(bt, Some("text" | "input_text" | "output_text"))
                        || (keep_media && bt == Some("image_url"));
                    if !ok {
                        let name = match bo.get("type") {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) => value_to_py_str(other),
                            None => "None".to_string(),
                        };
                        refused.insert(name);
                    }
                } else {
                    let tname = match block {
                        Value::Null => "NoneType",
                        Value::Bool(_) => "bool",
                        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
                        Value::Number(_) => "float",
                        Value::String(_) => "str",
                        Value::Array(_) => "list",
                        Value::Object(_) => "dict",
                    };
                    refused.insert(tname.to_string());
                }
            }
            if refused.is_empty() {
                None
            } else {
                let joined: Vec<String> = refused.into_iter().collect();
                Some(format!("content_blocks={}", joined.join(",")))
            }
        }
        other => {
            let tname = match other {
                Value::Bool(_) => "bool",
                Value::Number(n) if n.is_i64() || n.is_u64() => "int",
                Value::Number(_) => "float",
                Value::Object(_) => "dict",
                _ => "object",
            };
            Some(format!("content_type={tname}"))
        }
    }
}

pub fn portable_projection(
    messages: &[Value],
    keep_media: bool,
    keep_historical_context: bool,
) -> Value {
    let provider_fields: HashSet<&str> = PROVIDER_CONTINUATION_FIELDS.iter().copied().collect();
    let mut private_allowed: HashSet<&str> = PORTABLE_PRIVATE_FIELDS.iter().copied().collect();
    if keep_media {
        private_allowed.extend(MEDIA_PRIVATE_FIELDS.iter().copied());
    }
    let mut projected: Vec<Value> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let Some(mobj) = message.as_object() else {
            continue;
        };
        if is_truthy(mobj.get("_contextComposer")) {
            if keep_historical_context
                && mobj.get("role").and_then(Value::as_str) == Some("user")
                && mobj.get("carrier").and_then(Value::as_str) == Some("tail_context")
                && content_refusal(mobj.get("content").unwrap_or(&Value::Null), false).is_none()
            {
                let mut kept = Map::new();
                for &k in &[
                    "role",
                    "content",
                    "carrier",
                    "_isMeta",
                    "_contextComposer",
                    "_contextBlocks",
                ] {
                    if let Some(v) = mobj.get(k) {
                        kept.insert(k.to_string(), v.clone());
                    }
                }
                projected.push(Value::Object(kept));
            }
            continue;
        }
        let default_empty = Value::String(String::new());
        let mut reason = content_refusal(mobj.get("content").unwrap_or(&default_empty), keep_media);
        let mut portable = Map::new();
        for (k, v) in mobj {
            if !provider_fields.contains(k.as_str()) {
                portable.insert(k.clone(), v.clone());
            }
        }
        if reason.is_none() {
            let mut private: Vec<String> = portable
                .keys()
                .filter(|k| k.starts_with('_') && !private_allowed.contains(k.as_str()))
                .cloned()
                .collect();
            private.sort();
            if !private.is_empty() {
                reason = Some(format!("private_fields={}", private.join(",")));
            }
        }
        if let Some(r) = reason {
            return json!({
                "projected": Value::Null,
                "refusal": {
                    "index": index as i64,
                    "role": mobj.get("role").cloned().unwrap_or(Value::Null),
                    "reason": r,
                }
            });
        }
        if portable.get("role").and_then(Value::as_str) == Some("assistant")
            && !is_truthy(portable.get("content"))
            && !is_truthy(portable.get("tool_calls"))
        {
            continue;
        }
        projected.push(Value::Object(portable));
    }
    if projected
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("assistant")
    {
        return json!({
            "projected": Value::Array(projected),
            "refusal": Value::Null,
        });
    }
    let last_idx = (messages.len() as i64) - 1;
    let last_role = messages
        .last()
        .and_then(|m| m.get("role"))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "projected": Value::Null,
        "refusal": {
            "index": last_idx,
            "role": last_role,
            "reason": "no_final_assistant_text",
        }
    })
}

pub fn first_changed_header(recorded: &[Value], current: &[Value]) -> Value {
    for (index, old) in recorded.iter().enumerate() {
        let new = current.get(index);
        let differs = match (old.as_array(), new.and_then(Value::as_array)) {
            (_, None) => true,
            (Some(old_arr), Some(new_arr)) => old_arr
                .iter()
                .enumerate()
                .any(|(pos, field)| !field.is_null() && new_arr.get(pos) != Some(field)),
            _ => new != Some(old),
        };
        if differs {
            return json!([
                index as i64,
                old.clone(),
                new.cloned().unwrap_or(Value::Null),
            ]);
        }
    }
    if current.len() != recorded.len() {
        let next = current.get(recorded.len()).cloned().unwrap_or(Value::Null);
        return json!([recorded.len() as i64, Value::Null, next]);
    }
    Value::Null
}

pub fn clean_finish_closing_message(task: &Value, messages: &[Value]) -> Value {
    if !is_truthy(task.get("_toolLoopCleanFinish")) {
        return Value::Null;
    }
    let Some(content) = task.get("content").and_then(Value::as_str) else {
        return Value::Null;
    };
    if content.trim().is_empty() {
        return Value::Null;
    }
    let mut start = messages.len();
    while start > 0 && messages[start - 1].get("role").and_then(Value::as_str) == Some("tool") {
        start -= 1;
    }
    if start == 0 || start == messages.len() {
        return Value::Null;
    }
    if messages[start - 1].get("role").and_then(Value::as_str) != Some("assistant") {
        return Value::Null;
    }
    let calls = messages[start - 1]
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if calls.is_empty() {
        return Value::Null;
    }
    let mut answered: Vec<String> = messages[start..]
        .iter()
        .map(|m| value_to_py_str(m.get("tool_call_id").unwrap_or(&Value::Null)))
        .collect();
    answered.sort();
    let mut expected: Vec<String> = calls
        .iter()
        .map(|c| value_to_py_str(c.get("id").unwrap_or(&Value::Null)))
        .collect();
    expected.sort();
    if expected != answered {
        return Value::Null;
    }
    json!({"role": "assistant", "content": content})
}

// ── durable_chat_replay.py ──

#[allow(clippy::too_many_arguments)]
pub fn build_public_task(
    task_id: &str,
    status: &str,
    conv_id: &str,
    content: &str,
    thinking: &str,
    error: &Value,
    metadata: &Map<String, Value>,
    created_at_ms: i64,
    updated_at_ms: i64,
    completed_at_ms: i64,
    event_replay: &Value,
    terminal: bool,
) -> Value {
    let created_at = if created_at_ms != 0 {
        (created_at_ms as f64) / 1000.0
    } else {
        0.0
    };
    let updated_at = if updated_at_ms != 0 {
        (updated_at_ms as f64) / 1000.0
    } else {
        created_at
    };
    let finished_at = if terminal && completed_at_ms != 0 {
        json!((completed_at_ms as f64) / 1000.0)
    } else {
        Value::Null
    };
    let mut task = Map::new();
    task.insert("id".to_string(), Value::String(task_id.to_string()));
    task.insert("kind".to_string(), Value::String("chat".to_string()));
    task.insert("status".to_string(), Value::String(status.to_string()));
    task.insert("convId".to_string(), Value::String(conv_id.to_string()));
    task.insert("content".to_string(), Value::String(content.to_string()));
    task.insert("thinking".to_string(), Value::String(thinking.to_string()));
    task.insert("error".to_string(), error.clone());
    task.insert("created_at".to_string(), json!(created_at));
    task.insert("updated_at".to_string(), json!(updated_at));
    task.insert("finished_at".to_string(), finished_at);
    task.insert("event_replay".to_string(), event_replay.clone());
    task.insert(
        "meta".to_string(),
        if !conv_id.is_empty() {
            json!({"convId": conv_id})
        } else {
            json!({})
        },
    );
    for &field in PUBLIC_RESULT_METADATA_FIELDS {
        if let Some(v) = metadata.get(field) {
            task.insert(field.to_string(), v.clone());
        }
    }
    Value::Object(task)
}

pub fn enrich_terminal_payload(
    payload: &Value,
    terminal: bool,
    terminal_payload_loaded: bool,
    content: &str,
    thinking: &str,
    error: &Value,
    terminal_event_types: &HashSet<String>,
) -> Value {
    if !terminal || !terminal_payload_loaded {
        return payload.clone();
    }
    let Some(mut enriched) = payload.as_object().cloned() else {
        return payload.clone();
    };
    if !content.is_empty() {
        enriched.insert("content".to_string(), Value::String(content.to_string()));
    }
    if !thinking.is_empty() {
        enriched.insert("thinking".to_string(), Value::String(thinking.to_string()));
    }
    if !error.is_null() {
        enriched.insert("error".to_string(), error.clone());
    }
    let mut events = Vec::new();
    if let Some(arr) = payload.get("events").and_then(Value::as_array) {
        for source in arr {
            if let Some(mut ev) = source.as_object().cloned() {
                let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
                if terminal_event_types.contains(et) {
                    if !content.is_empty() {
                        ev.entry("content".to_string())
                            .or_insert_with(|| Value::String(content.to_string()));
                    }
                    if !thinking.is_empty() {
                        ev.entry("thinking".to_string())
                            .or_insert_with(|| Value::String(thinking.to_string()));
                    }
                    if !error.is_null() {
                        ev.entry("error".to_string())
                            .or_insert_with(|| error.clone());
                    }
                }
                events.push(Value::Object(ev));
            } else {
                events.push(source.clone());
            }
        }
    }
    enriched.insert("events".to_string(), Value::Array(events));
    Value::Object(enriched)
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "model_and_replay.normalize_chat_mode" => Ok(normalize_chat_mode(payload.get("cfg"))
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null)),
        "model_and_replay.chat_mode_defaults" => Ok(Value::Object(chat_mode_defaults())),
        "model_and_replay.apply_chat_mode" => {
            let (effective, mode, changed) = apply_chat_mode(payload.get("cfg"));
            Ok(json!({
                "effective": Value::Object(effective),
                "mode": mode,
                "changed": changed,
            }))
        }
        "model_and_replay.resolve_max_output_tokens" => {
            let empty = Value::Object(Map::new());
            Ok(Value::from(resolve_max_output_tokens(
                payload.get("cfg").unwrap_or(&empty),
            )))
        }
        "model_and_replay.has_ultrathink_keyword" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(has_ultrathink_keyword(text)))
        }
        "model_and_replay.extract_latest_user_text" => {
            let empty = Value::Object(Map::new());
            Ok(Value::String(extract_latest_user_text(
                payload.get("cfg").unwrap_or(&empty),
            )))
        }
        "model_and_replay.resolve_model_config" => {
            let empty = Value::Object(Map::new());
            let cfg = payload.get("cfg").unwrap_or(&empty);
            let defaults = payload.get("defaults").unwrap_or(&empty);
            let remote = payload
                .get("remote_worktree_active")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let plan_mode = payload
                .get("plan_mode")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(resolve_model_config(cfg, defaults, remote, plan_mode))
        }
        "model_and_replay.prepare_tool_history" => {
            let th = payload.get("tool_history").unwrap_or(&Value::Null);
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            let wants_th = payload
                .get("wants_thinking_block")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let wants_r = payload
                .get("wants_reasoning")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let wants_sig = payload
                .get("wants_thought_sig")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            prepare_tool_history(th, model, wants_th, wants_r, wants_sig)
        }
        "model_and_replay.digest" => Ok(Value::String(sha256_canonical_digest(
            payload.get("value").unwrap_or(&Value::Null),
        ))),
        "model_and_replay.interaction_mode" => {
            let empty = Value::Object(Map::new());
            Ok(interaction_mode(payload.get("config").unwrap_or(&empty)))
        }
        "model_and_replay.policy_fields" => {
            let empty = Value::Object(Map::new());
            let config = payload.get("config").unwrap_or(&empty);
            let ver = as_int_like(payload.get("tool_replay_projection_version")).unwrap_or(3);
            let norm = payload.get("normalized_context_flags").unwrap_or(&empty);
            Ok(policy_fields_vec(config, ver, norm))
        }
        "model_and_replay.effective_policy_fields" => {
            let empty = Map::new();
            let fields = payload
                .get("fields")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let disabled: Vec<String> = payload
                .get("disabled_context_blocks")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            let norm_tools = payload
                .get("normalized_tools_flags")
                .and_then(Value::as_object);
            Ok(Value::Object(effective_policy_fields(
                fields, &disabled, norm_tools,
            )))
        }
        "model_and_replay.policy_witness_drift" => {
            let cached = payload.get("cached").unwrap_or(&Value::Null);
            let current_fields = payload.get("current_fields").unwrap_or(&Value::Null);
            let current_digest = payload
                .get("current_digest")
                .and_then(Value::as_str)
                .unwrap_or("");
            let old_eff = payload.get("old_effective").and_then(Value::as_object);
            let new_eff = payload.get("new_effective").and_then(Value::as_object);
            Ok(Value::Array(
                policy_witness_drift(cached, current_fields, current_digest, old_eff, new_eff)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ))
        }
        "model_and_replay.portable_drift" => {
            let drift: Vec<String> = payload
                .get("drift")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            Ok(Value::Bool(portable_drift(&drift)))
        }
        "model_and_replay.portable_projection" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let keep_media = payload
                .get("keep_media")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let keep_hist = payload
                .get("keep_historical_context")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(portable_projection(msgs, keep_media, keep_hist))
        }
        "model_and_replay.first_changed_header" => {
            let rec = payload
                .get("recorded")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let cur = payload
                .get("current")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(first_changed_header(rec, cur))
        }
        "model_and_replay.clean_finish_closing_message" => {
            let empty = Value::Object(Map::new());
            let task = payload.get("task").unwrap_or(&empty);
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(clean_finish_closing_message(task, msgs))
        }
        "model_and_replay.route_fields" => Ok(json!({
            "policy_fields": POLICY_FIELDS,
            "route_fields": ROUTE_FIELDS,
            "portable_drift_fields": PORTABLE_DRIFT_FIELDS,
            "public_result_metadata_fields": PUBLIC_RESULT_METADATA_FIELDS,
        })),
        "model_and_replay.build_public_task" => {
            let empty_map = Map::new();
            Ok(build_public_task(
                payload.get("task_id").and_then(Value::as_str).unwrap_or(""),
                payload.get("status").and_then(Value::as_str).unwrap_or(""),
                payload.get("conv_id").and_then(Value::as_str).unwrap_or(""),
                payload.get("content").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload.get("error").unwrap_or(&Value::Null),
                payload
                    .get("metadata")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                as_int_like(payload.get("created_at_ms")).unwrap_or(0),
                as_int_like(payload.get("updated_at_ms")).unwrap_or(0),
                as_int_like(payload.get("completed_at_ms")).unwrap_or(0),
                payload
                    .get("event_replay")
                    .unwrap_or(&Value::Object(Map::new())),
                payload
                    .get("terminal")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ))
        }
        "model_and_replay.enrich_terminal_payload" => {
            let empty = Value::Object(Map::new());
            let term_types: HashSet<String> = payload
                .get("terminal_event_types")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            Ok(enrich_terminal_payload(
                payload.get("payload").unwrap_or(&empty),
                payload
                    .get("terminal")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("terminal_payload_loaded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload.get("content").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload.get("error").unwrap_or(&Value::Null),
                &term_types,
            ))
        }
        _ => {
            if let Some(res) =
                crate::deep_trace_replay_inspector::dispatch_model_replay(op, payload)?
            {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown model_and_replay op: {op}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_mode_and_ultrathink_work() {
        assert_eq!(
            normalize_chat_mode(Some(&json!({"chatMode": "Studio"}))),
            Some("chat")
        );
        assert!(has_ultrathink_keyword("Please ULTRATHINK about this"));
        assert!(!has_ultrathink_keyword("superthinking"));
        assert_eq!(resolve_max_output_tokens(&json!({"maxTokens": 4096})), 4096);
        assert_eq!(
            resolve_max_output_tokens(&json!({"maxTokens": null})),
            128_000
        );
    }

    #[test]
    fn tool_history_pairs_occurrences_and_rejects_unmatched() {
        let th = json!([{
            "assistantContent": "working",
            "thinking": "step",
            "thinkingSignature": "sig",
            "toolCalls": [{"id": "c1", "name": "read_files", "arguments": "{\"path\":\"a\"}"}],
            "toolResults": [{"tool_call_id": "c1", "content": "ok"}]
        }]);
        let res = prepare_tool_history(&th, "claude", true, false, false).expect("valid");
        assert_eq!(res["injected_rounds"], 1);
        assert_eq!(res["injected_calls"], 1);
        assert_eq!(res["thinking_blocks_attached"], 1);

        let bad = json!([{
            "toolCalls": [{"id": "c1", "name": "read_files", "arguments": "{}"}],
            "toolResults": []
        }]);
        let err = prepare_tool_history(&bad, "claude", false, false, false).unwrap_err();
        assert_eq!(err.error_type, "ContinueToolHistoryProtocolError");
    }

    #[test]
    fn portable_projection_strips_provider_state_and_refuses_unknown_private() {
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "done", "reasoning_content": "r", "thinking_signature": "s"}),
        ];
        let res = portable_projection(&msgs, false, false);
        assert!(res["refusal"].is_null());
        assert_eq!(res["projected"].as_array().unwrap().len(), 2);
        assert!(res["projected"][1].get("reasoning_content").is_none());

        let bad = vec![json!({"role": "assistant", "content": "done", "_unknownPrivate": 1})];
        let res2 = portable_projection(&bad, false, false);
        assert!(res2["projected"].is_null());
        assert_eq!(res2["refusal"]["reason"], "private_fields=_unknownPrivate");
    }
}
