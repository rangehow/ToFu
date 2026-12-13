//! User-confirmed forward recovery policy, ported from
//! `packages/tofu-conversation-sync/src`.

use serde_json::{json, Map, Value};

use crate::schema_validation::CompiledSchemaSet;

const FORWARD_CONFIG_FIELDS: &[&str] = &[
    "model",
    "modelRef",
    "routing",
    "preset",
    "maxTokens",
    "temperature",
    "topP",
    "thinkingEnabled",
    "thinkingDepth",
    "reasoningEffort",
    "systemPrompt",
    "memoryEnabled",
    "projectEnabled",
    "projectPath",
    "projectPaths",
    "searchMode",
    "tools",
    "toolMode",
    "mcpServers",
    "disabledTools",
    "preferredProviderId",
    "systemPromptMode",
    "systemPromptBlocks",
    "fetchEnabled",
    "codeExecEnabled",
    "schedulerEnabled",
    "readOnlyPaths",
    "autoApply",
    "project_remote",
    "browserEnabled",
    "desktopEnabled",
    "convDesktopEnabled",
    "imageGenEnabled",
    "humanGuidanceEnabled",
    "browserClientId",
    "chatMode",
    "cache",
    "responses",
    "compaction",
    "autoTranslate",
    "langCorrectionEnabled",
    "uiLang",
    "language",
    "outputLanguage",
    "translationEnabled",
    "stream",
];

const NESTED_RECEIPT_KEYS: &[&str] = &[
    "toolRounds",
    "tool_calls",
    "calls",
    "results",
    "steps",
    "children",
    "programRuns",
    "_programRuns",
    "toolResults",
    "childCalls",
    "childResults",
];

const SPAWN_TOOL_NAMES: &[&str] = &["spawn_agents", "manage_agents", "task", "agent"];

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Strip opaque Responses reasoning/compaction/state-origin items from assistant messages.
pub fn fresh_recovery_model_messages(messages: &[Value], state_origin_type: &str) -> Vec<Value> {
    let mut result = Vec::with_capacity(messages.len());
    for message in messages {
        let Some(obj) = message.as_object() else {
            result.push(message.clone());
            continue;
        };
        let is_assistant = obj.get("role").and_then(Value::as_str) == Some("assistant");
        let Some(items) = obj.get("_responses_items").and_then(Value::as_array) else {
            result.push(message.clone());
            continue;
        };
        if !is_assistant {
            result.push(message.clone());
            continue;
        }
        let retained: Vec<Value> = items
            .iter()
            .filter(|item| {
                let Some(io) = item.as_object() else {
                    return true;
                };
                let t = io.get("type").and_then(Value::as_str).unwrap_or("");
                t != "reasoning" && t != "compaction" && t != state_origin_type
            })
            .cloned()
            .collect();
        let mut detached = obj.clone();
        if retained.is_empty() {
            detached.remove("_responses_items");
        } else {
            detached.insert("_responses_items".to_owned(), Value::Array(retained));
        }
        result.push(Value::Object(detached));
    }
    result
}

pub fn continuation_prompt(objective: &str) -> String {
    let mut text = String::from(
        "请从本会话已保存的上下文、结果和进度继续完成原来未完成的任务，只处理尚未完成的部分。\
         这是我确认的新一轮有限预算；此前未确认的用量记录保持不变。\
         先检查已有结果，不要重新发送中断的模型请求或重复已完成的操作。\
         原任务和约束仍然适用，但不要重新启动旧的自动运行流程。",
    );
    if !objective.is_empty() {
        text.push_str("\n\n原任务（已保存的用户要求，不恢复旧运行实例）：\n");
        text.push_str(objective);
    }
    text
}

pub fn output_reserve(config: &Map<String, Value>) -> i64 {
    match config.get("maxTokens") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64().filter(|&v| v > 0).unwrap_or(4096),
        _ => 4096,
    }
}

pub fn compute_budget(
    config: &Map<String, Value>,
    attempt: &Map<String, Value>,
    budget_props: &Map<String, Value>,
    input_tokens: i64,
) -> Map<String, Value> {
    let mut defaults = Map::new();
    for (k, schema) in budget_props {
        if let Some(d) = schema.as_object().and_then(|s| s.get("default")) {
            defaults.insert(k.clone(), d.clone());
        }
    }
    let max_tokens_cap = budget_props
        .get("maxTokens")
        .and_then(Value::as_object)
        .and_then(|s| s.get("maximum"))
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    let default_max_tokens = defaults
        .get("maxTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reserve = output_reserve(config);
    let sized = 2i64.saturating_mul(input_tokens.saturating_add(reserve));
    let mut max_tokens = default_max_tokens.max(sized).min(max_tokens_cap);
    let mut max_tool_calls = defaults
        .get("maxToolCalls")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut duration_seconds = defaults
        .get("durationSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    if let Some(limits) = config.get("executionLimits").and_then(Value::as_object) {
        if let Some(Value::Number(n)) = limits.get("max_tokens") {
            if !n.is_f64() {
                if let Some(cap) = n.as_i64() {
                    if cap >= 0 {
                        max_tokens = max_tokens.min(cap);
                    }
                }
            }
        }
        if let Some(Value::Number(n)) = limits.get("max_tool_calls") {
            if !n.is_f64() {
                if let Some(cap) = n.as_i64() {
                    if cap >= 0 {
                        max_tool_calls = max_tool_calls.min(cap);
                    }
                }
            }
        }
        let deadline = limits.get("deadline").and_then(Value::as_f64);
        let created = attempt.get("createdAt").and_then(Value::as_f64);
        if let (Some(d), Some(c)) = (deadline, created) {
            if d.is_finite() && c.is_finite() {
                let dur = (d - c / 1000.0).ceil() as i64;
                duration_seconds = duration_seconds.min(dur).max(1);
            }
        }
    }

    defaults.insert("maxTokens".to_owned(), Value::from(max_tokens));
    defaults.insert("maxToolCalls".to_owned(), Value::from(max_tool_calls));
    defaults.insert("durationSeconds".to_owned(), Value::from(duration_seconds));
    defaults
}

/// Inspect saved receipts in `projection` for forward recovery safety.
/// Returns `{"status": "confirmed"}`, `{"status": "unconfirmed"}`, or
/// `{"status": "needs_inspection", "effectRows": [...], "pendingOperationIds": [...]}`.
pub fn scan_operations_confirmed(
    projection: &Map<String, Value>,
    schemas: Option<&CompiledSchemaSet>,
) -> Value {
    let mut stack: Vec<Value> = vec![
        projection
            .get("toolRounds")
            .cloned()
            .unwrap_or_else(|| json!([])),
        projection
            .get("programRuns")
            .cloned()
            .unwrap_or_else(|| json!([])),
        projection
            .get("_programRuns")
            .cloned()
            .unwrap_or_else(|| json!([])),
    ];
    let mut effect_rows: Vec<Value> = Vec::new();
    let mut pending_op_ids: Vec<String> = Vec::new();

    while let Some(value) = stack.pop() {
        if let Value::Array(arr) = value {
            stack.extend(arr);
            continue;
        }
        let Some(obj) = value.as_object() else {
            continue;
        };
        if let Some(effect) = obj.get("executionEffect") {
            if let Some(set) = schemas {
                if set.decode("ToolExecutionEffect", effect).is_err() {
                    return json!({"status": "unconfirmed"});
                }
            }
        }
        let effect_obj = obj.get("executionEffect").and_then(Value::as_object);
        if let Some(eff) = effect_obj {
            effect_rows.push(Value::Object(obj.clone()));
            if eff.get("recovery").and_then(Value::as_str) != Some("read_only") {
                let state = eff.get("state").and_then(Value::as_str).unwrap_or("");
                let uncertain = !matches!(state, "returned" | "not_started")
                    || (obj.get("status").and_then(Value::as_str) == Some("error")
                        && is_truthy(eff.get("inspection")));
                if uncertain {
                    if let Some(op_id) = eff.get("operationId").and_then(Value::as_str) {
                        pending_op_ids.push(op_id.to_owned());
                    } else {
                        return json!({"status": "unconfirmed"});
                    }
                }
            }
        }
        let occurrence = (is_truthy(obj.get("toolName"))
            && (obj.contains_key("toolCallId")
                || obj.contains_key("toolArgs")
                || obj.contains_key("executionEffect")))
            || (is_truthy(obj.get("name"))
                && (obj.contains_key("call_id") || obj.contains_key("id")));
        if occurrence && effect_obj.is_none() {
            let st = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(st, "done" | "completed" | "rejected") {
                return json!({"status": "unconfirmed"});
            }
        }
        if is_truthy(obj.get("_programSynthetic")) {
            let pst = obj
                .get("programStatus")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(pst, "completed" | "error" | "failed" | "rejected") {
                return json!({"status": "unconfirmed"});
            }
        }
        if obj.get("exitCode").and_then(Value::as_str) == Some("background") {
            return json!({"status": "unconfirmed"});
        }
        if let Some(tn) = obj.get("toolName").and_then(Value::as_str) {
            if SPAWN_TOOL_NAMES.contains(&tn) {
                let not_started = effect_obj
                    .and_then(|e| e.get("state"))
                    .and_then(Value::as_str)
                    == Some("not_started");
                if !not_started {
                    return json!({"status": "unconfirmed"});
                }
            }
        }
        if is_truthy(obj.get("_swarmSnapshot")) {
            return json!({"status": "unconfirmed"});
        }
        for key in NESTED_RECEIPT_KEYS {
            if let Some(child) = obj.get(*key) {
                if child.is_array() || child.is_object() {
                    stack.push(child.clone());
                }
            }
        }
    }

    if !pending_op_ids.is_empty() {
        return json!({
            "status": "needs_inspection",
            "effectRows": effect_rows,
            "pendingOperationIds": pending_op_ids,
        });
    }
    json!({"status": "confirmed"})
}

/// Extract filtered forward config, objective, initial budget, and preliminary
/// eligibility check for `prepare_usage_recovery`.
pub fn prepare_recovery_base(
    source: &Map<String, Value>,
    attempt: &Map<String, Value>,
    conversation_id: &str,
    turn_id: &str,
    budget_props: &Map<String, Value>,
) -> Value {
    let empty_map = Map::new();
    let projection = source
        .get("projection")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let config = attempt
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let mut forward = Map::new();
    for &key in FORWARD_CONFIG_FIELDS {
        if let Some(val) = config.get(key) {
            forward.insert(key.to_owned(), val.clone());
        }
    }
    forward.insert("autopilot".to_owned(), Value::Bool(false));
    forward.insert("activeFlow".to_owned(), Value::String(String::new()));
    forward.insert("planMode".to_owned(), Value::Bool(false));

    let objective: String = config
        .get("_goalObjective")
        .and_then(Value::as_str)
        .map(|s| s.chars().take(32768).collect())
        .unwrap_or_default();

    let budget = compute_budget(config, attempt, budget_props, 0);
    let max_tokens = budget.get("maxTokens").and_then(Value::as_i64).unwrap_or(0);

    let actor_ok = source.get("actor").and_then(Value::as_str) == Some("assistant");
    let status_ok = matches!(
        source.get("status").and_then(Value::as_str),
        Some("failed" | "interrupted")
    );
    let usage_incomplete = projection.get("usageComplete") == Some(&Value::Bool(false));
    let att_status_ok = matches!(
        attempt.get("status").and_then(Value::as_str),
        Some("completed" | "failed" | "interrupted" | "superseded")
    );

    let preliminary_reason = if !actor_ok || !status_ok || !usage_incomplete || !att_status_ok {
        "not_applicable"
    } else if (!is_truthy(config.get("model")) && !is_truthy(config.get("modelRef")))
        || max_tokens == 0
        || attempt.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || attempt.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
    {
        "configuration_unavailable"
    } else {
        "check_operations"
    };

    let model = forward
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            forward
                .get("modelRef")
                .and_then(Value::as_object)
                .and_then(|r| r.get("model_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_owned();

    json!({
        "forward": Value::Object(forward),
        "objective": objective,
        "budget": Value::Object(budget),
        "preliminaryReason": preliminary_reason,
        "model": model,
        "outputReserve": output_reserve(config),
        "continuationPrompt": continuation_prompt(&objective),
    })
}

pub fn build_recovery_preview(
    conversation_id: &str,
    turn_id: &str,
    source_projection_revision: i64,
    reason: &str,
    budget: &Map<String, Value>,
) -> Value {
    let mut b = budget.clone();
    let mt = b
        .get("maxTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(1);
    b.insert("maxTokens".to_owned(), Value::from(mt));
    json!({
        "ok": true,
        "conversationId": conversation_id,
        "sourceTurnId": turn_id,
        "sourceProjectionRevision": source_projection_revision,
        "state": if reason == "ready" { "ready" } else { "blocked" },
        "reason": reason,
        "budget": Value::Object(b),
    })
}

/// Compute budget + budget-sufficiency reason + preview in a single pass.
#[allow(clippy::too_many_arguments)]
pub fn finalize_recovery_preview(
    conversation_id: &str,
    turn_id: &str,
    source_projection_revision: i64,
    config: &Map<String, Value>,
    attempt: &Map<String, Value>,
    budget_props: &Map<String, Value>,
    input_tokens: Option<i64>,
    output_reserve: i64,
    fallback_reason: &str,
    fallback_budget: &Map<String, Value>,
) -> Value {
    if let Some(required_input) = input_tokens {
        let budget = compute_budget(config, attempt, budget_props, required_input);
        let max_tokens = budget.get("maxTokens").and_then(Value::as_i64).unwrap_or(0);
        let reason = if max_tokens < required_input + output_reserve {
            "budget_insufficient"
        } else {
            "ready"
        };
        build_recovery_preview(
            conversation_id,
            turn_id,
            source_projection_revision,
            reason,
            &budget,
        )
    } else {
        build_recovery_preview(
            conversation_id,
            turn_id,
            source_projection_revision,
            fallback_reason,
            fallback_budget,
        )
    }
}

pub fn build_confirmed_recovery(
    source: &Map<String, Value>,
    preview: &Map<String, Value>,
    plan_config: &Map<String, Value>,
    objective: &str,
    body: &Map<String, Value>,
    now: f64,
) -> Result<Value, (String, String)> {
    if body.get("expectedProjectionRevision") != source.get("projectionRevision") {
        return Err((
            "projection_conflict".to_owned(),
            "Saved progress changed. Check recovery again.".to_owned(),
        ));
    }
    if preview.get("state").and_then(Value::as_str) != Some("ready") {
        let reason = preview
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("blocked");
        return Err(("usage_recovery_blocked".to_owned(), reason.to_owned()));
    }
    if body.get("budget") != preview.get("budget") {
        return Err((
            "usage_recovery_budget_changed".to_owned(),
            "Check the new budget again.".to_owned(),
        ));
    }
    let budget = body
        .get("budget")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let max_tokens = budget.get("maxTokens").cloned().unwrap_or(json!(0));
    let max_tool_calls = budget.get("maxToolCalls").cloned().unwrap_or(json!(0));
    let dur = budget
        .get("durationSeconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let mut config = plan_config.clone();
    config.insert(
        "executionLimits".to_owned(),
        json!({
            "max_tokens": max_tokens,
            "max_tool_calls": max_tool_calls,
            "deadline": now + dur,
        }),
    );
    let projection = json!({
        "content": continuation_prompt(objective),
        "usageRecovery": {
            "sourceTurnId": source.get("turnId").cloned().unwrap_or(Value::Null),
            "sourceProjectionRevision": source.get("projectionRevision").cloned().unwrap_or(Value::Null),
            "budget": Value::Object(budget),
        }
    });
    Ok(json!({
        "config": Value::Object(config),
        "projection": projection,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_recovery_retires_only_reasoning_compaction_and_origin_items() {
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({
                "role": "assistant",
                "content": "ok",
                "_responses_items": [
                    {"type": "reasoning", "id": "r1"},
                    {"type": "compaction", "id": "c1"},
                    {"type": "tofu_state_origin", "id": "o1"},
                    {"type": "function_call", "id": "f1"}
                ]
            }),
        ];
        let out = fresh_recovery_model_messages(&msgs, "tofu_state_origin");
        assert_eq!(out[1]["_responses_items"].as_array().unwrap().len(), 1);
        assert_eq!(out[1]["_responses_items"][0]["type"], "function_call");

        let props = json!({
            "maxTokens": {"minimum": 1, "maximum": 100000, "default": 40000},
            "maxToolCalls": {"minimum": 1, "maximum": 100, "default": 20},
            "durationSeconds": {"minimum": 1, "maximum": 600, "default": 120}
        });
        let preview = finalize_recovery_preview(
            "c1",
            "t1",
            3,
            json!({}).as_object().unwrap(),
            json!({}).as_object().unwrap(),
            props.as_object().unwrap(),
            Some(1000),
            2000,
            "not_applicable",
            json!({"maxTokens": 1}).as_object().unwrap(),
        );
        assert_eq!(preview["state"], "ready");
        assert_eq!(preview["reason"], "ready");
    }

    #[test]
    fn fresh_recovery_removes_empty_responses_items_and_preserves_non_assistant() {
        let msgs = vec![
            Value::Null,
            json!({"role": "user", "_responses_items": [{"type": "reasoning"}]}),
            json!({
                "role": "assistant",
                "content": "only reasoning",
                "_responses_items": [
                    {"type": "reasoning"},
                    {"type": "compaction"},
                    {"type": "origin_t"}
                ]
            }),
            json!({"role": "assistant", "content": "plain"}),
        ];
        let out = fresh_recovery_model_messages(&msgs, "origin_t");
        assert_eq!(out[0], Value::Null);
        assert_eq!(out[1]["_responses_items"], json!([{"type": "reasoning"}]));
        assert!(out[2].get("_responses_items").is_none());
        assert_eq!(out[3], msgs[3]);
    }

    #[test]
    fn output_reserve_continuation_prompt_and_budget_limits() {
        assert_eq!(output_reserve(json!({}).as_object().unwrap()), 4096);
        assert_eq!(
            output_reserve(json!({"maxTokens": 0}).as_object().unwrap()),
            4096
        );
        assert_eq!(
            output_reserve(json!({"maxTokens": -5}).as_object().unwrap()),
            4096
        );
        assert_eq!(
            output_reserve(json!({"maxTokens": 8192.0}).as_object().unwrap()),
            4096
        );
        assert_eq!(
            output_reserve(json!({"maxTokens": 8192}).as_object().unwrap()),
            8192
        );

        let no_obj = continuation_prompt("");
        assert!(!no_obj.contains("原任务（已保存的用户要求"));
        let with_obj = continuation_prompt("finish migration");
        assert!(with_obj.contains("finish migration"));

        let props = json!({
            "maxTokens": {"default": 10000, "maximum": 50000},
            "maxToolCalls": {"default": 20},
            "durationSeconds": {"default": 300}
        });
        // Input sizing scales to 2*(input+reserve), clamped by maximum, then tightened by executionLimits.
        let cfg = json!({
            "maxTokens": 4000,
            "executionLimits": {
                "max_tokens": 18000,
                "max_tool_calls": 5,
                "deadline": 1050.2
            }
        });
        let attempt = json!({"createdAt": 1_000_000.0});
        let budget = compute_budget(
            cfg.as_object().unwrap(),
            attempt.as_object().unwrap(),
            props.as_object().unwrap(),
            10_000,
        );
        // 2*(10000+4000)=28000 -> capped by executionLimits.max_tokens=18000; deadline-created = 50.2 -> ceil=51.
        assert_eq!(budget["maxTokens"], 18000);
        assert_eq!(budget["maxToolCalls"], 5);
        assert_eq!(budget["durationSeconds"], 51);

        // Past deadline clamps durationSeconds to at least 1.
        let past_cfg = json!({"executionLimits": {"deadline": 500.0}});
        let past_budget = compute_budget(
            past_cfg.as_object().unwrap(),
            attempt.as_object().unwrap(),
            props.as_object().unwrap(),
            100,
        );
        assert_eq!(past_budget["durationSeconds"], 1);
    }

    #[test]
    fn scan_operations_confirmed_distinguishes_confirmed_inspection_and_unconfirmed() {
        let schemas = json!({
            "ToolExecutionEffect": {
                "type": "object",
                "required": ["state"],
                "properties": {"state": {"type": "string"}}
            }
        });
        let set = CompiledSchemaSet::compile(schemas.as_object().unwrap());

        // Safe confirmed projection: read_only effect, returned effect, done tool, completed program, not_started spawn.
        let safe = json!({
            "toolRounds": [
                {"toolName": "read_files", "toolCallId": "c1", "status": "done"},
                {"toolName": "write_file", "toolCallId": "c2", "status": "done", "executionEffect": {"state": "returned"}},
                {"toolName": "search", "toolCallId": "c3", "status": "error", "executionEffect": {"state": "running", "recovery": "read_only"}},
                {"toolName": "spawn_agents", "toolCallId": "c4", "status": "rejected", "executionEffect": {"state": "not_started"}}
            ],
            "programRuns": [
                {"_programSynthetic": true, "programStatus": "completed"}
            ]
        });
        assert_eq!(
            scan_operations_confirmed(safe.as_object().unwrap(), Some(&set)),
            json!({"status": "confirmed"})
        );

        // Uncertain effect WITH operationId yields needs_inspection with pendingOperationIds.
        let inspect = json!({
            "toolRounds": [{
                "toolName": "write_file",
                "toolCallId": "c1",
                "status": "running",
                "executionEffect": {"state": "dispatched", "operationId": "op-42"}
            }]
        });
        let res = scan_operations_confirmed(inspect.as_object().unwrap(), Some(&set));
        assert_eq!(res["status"], "needs_inspection");
        assert_eq!(res["pendingOperationIds"], json!(["op-42"]));
        assert_eq!(res["effectRows"].as_array().unwrap().len(), 1);

        // Error round with inspection flag also yields needs_inspection.
        let err_inspect = json!({
            "toolRounds": [{
                "toolName": "write_file",
                "toolCallId": "c1",
                "status": "error",
                "executionEffect": {"state": "returned", "inspection": true, "operationId": "op-99"}
            }]
        });
        let res2 = scan_operations_confirmed(err_inspect.as_object().unwrap(), Some(&set));
        assert_eq!(res2["status"], "needs_inspection");
        assert_eq!(res2["pendingOperationIds"], json!(["op-99"]));

        // Every unsafe condition fails closed as unconfirmed.
        for bad_proj in [
            // Invalid schema on executionEffect.
            json!({"toolRounds": [{"toolName": "write_file", "executionEffect": {"state": 123}}]}),
            // Uncertain effect without operationId.
            json!({"toolRounds": [{"toolName": "write_file", "executionEffect": {"state": "dispatched"}}]}),
            // Occurrence without effect and non-terminal status.
            json!({"toolRounds": [{"toolName": "read_files", "toolCallId": "c1", "status": "running"}]}),
            // Synthetic program still running.
            json!({"programRuns": [{"_programSynthetic": true, "programStatus": "running"}]}),
            // Background command exitCode.
            json!({"toolRounds": [{"exitCode": "background"}]}),
            // Spawn tool that already started (even nested under children).
            json!({"toolRounds": [{"children": [{"toolName": "spawn_agents", "executionEffect": {"state": "returned"}}]}]}),
            // Swarm snapshot present.
            json!({"_programRuns": [{"_swarmSnapshot": {"members": []}}]}),
        ] {
            assert_eq!(
                scan_operations_confirmed(bad_proj.as_object().unwrap(), Some(&set)),
                json!({"status": "unconfirmed"}),
                "expected unconfirmed for {bad_proj}"
            );
        }
    }

    #[test]
    fn prepare_recovery_base_finalize_and_confirmed_recovery_enforce_gates() {
        let props = json!({
            "maxTokens": {"default": 20000, "maximum": 100000},
            "maxToolCalls": {"default": 15},
            "durationSeconds": {"default": 90}
        });
        let source = json!({
            "turnId": "t1",
            "actor": "assistant",
            "status": "interrupted",
            "projectionRevision": 5,
            "projection": {"usageComplete": false}
        });
        let attempt = json!({
            "turnId": "t1",
            "conversationId": "c1",
            "status": "interrupted",
            "config": {
                "modelRef": {"model_id": "claude-sonnet"},
                "temperature": 0.2,
                "autopilot": true,
                "activeFlow": "goal",
                "planMode": true,
                "_secretKey": "must-not-forward",
                "_goalObjective": "complete task"
            }
        });
        let base = prepare_recovery_base(
            source.as_object().unwrap(),
            attempt.as_object().unwrap(),
            "c1",
            "t1",
            props.as_object().unwrap(),
        );
        assert_eq!(base["preliminaryReason"], "check_operations");
        assert_eq!(base["model"], "claude-sonnet");
        assert_eq!(base["forward"]["autopilot"], false);
        assert_eq!(base["forward"]["activeFlow"], "");
        assert_eq!(base["forward"]["planMode"], false);
        assert_eq!(base["forward"]["temperature"], 0.2);
        assert!(base["forward"].get("_secretKey").is_none());

        // Not applicable when usageComplete is true or actor is human.
        let mut complete_src = source.clone();
        complete_src["projection"]["usageComplete"] = json!(true);
        assert_eq!(
            prepare_recovery_base(
                complete_src.as_object().unwrap(),
                attempt.as_object().unwrap(),
                "c1",
                "t1",
                props.as_object().unwrap()
            )["preliminaryReason"],
            "not_applicable"
        );

        // Configuration unavailable when model missing or attempt turnId mismatches.
        let mut wrong_turn_att = attempt.clone();
        wrong_turn_att["turnId"] = json!("t-other");
        assert_eq!(
            prepare_recovery_base(
                source.as_object().unwrap(),
                wrong_turn_att.as_object().unwrap(),
                "c1",
                "t1",
                props.as_object().unwrap()
            )["preliminaryReason"],
            "configuration_unavailable"
        );

        // finalize_recovery_preview detects budget_insufficient and None fallback.
        let tight_props = json!({"maxTokens": {"default": 100, "maximum": 100}});
        let insuf = finalize_recovery_preview(
            "c1",
            "t1",
            5,
            json!({}).as_object().unwrap(),
            json!({}).as_object().unwrap(),
            tight_props.as_object().unwrap(),
            Some(500),
            4096,
            "unconfirmed",
            json!({"maxTokens": 0}).as_object().unwrap(),
        );
        assert_eq!(insuf["state"], "blocked");
        assert_eq!(insuf["reason"], "budget_insufficient");

        let fallback = finalize_recovery_preview(
            "c1",
            "t1",
            5,
            json!({}).as_object().unwrap(),
            json!({}).as_object().unwrap(),
            props.as_object().unwrap(),
            None,
            4096,
            "operations_unconfirmed",
            json!({"maxTokens": 0}).as_object().unwrap(),
        );
        assert_eq!(fallback["state"], "blocked");
        assert_eq!(fallback["reason"], "operations_unconfirmed");
        assert_eq!(fallback["budget"]["maxTokens"], 1);

        // build_confirmed_recovery enforces revision CAS, ready state, and budget match.
        let ready_preview = finalize_recovery_preview(
            "c1",
            "t1",
            5,
            json!({}).as_object().unwrap(),
            json!({}).as_object().unwrap(),
            props.as_object().unwrap(),
            Some(1000),
            4096,
            "not_applicable",
            json!({}).as_object().unwrap(),
        );
        let plan_cfg = base["forward"].as_object().unwrap();

        assert_eq!(
            build_confirmed_recovery(
                source.as_object().unwrap(),
                ready_preview.as_object().unwrap(),
                plan_cfg,
                "complete task",
                json!({"expectedProjectionRevision": 4, "budget": ready_preview["budget"]})
                    .as_object()
                    .unwrap(),
                1000.0
            ),
            Err((
                "projection_conflict".to_owned(),
                "Saved progress changed. Check recovery again.".to_owned()
            ))
        );
        assert_eq!(
            build_confirmed_recovery(
                source.as_object().unwrap(),
                fallback.as_object().unwrap(),
                plan_cfg,
                "complete task",
                json!({"expectedProjectionRevision": 5, "budget": fallback["budget"]})
                    .as_object()
                    .unwrap(),
                1000.0
            ),
            Err((
                "usage_recovery_blocked".to_owned(),
                "operations_unconfirmed".to_owned()
            ))
        );
        assert_eq!(
            build_confirmed_recovery(
                source.as_object().unwrap(),
                ready_preview.as_object().unwrap(),
                plan_cfg,
                "complete task",
                json!({"expectedProjectionRevision": 5, "budget": {"maxTokens": 1}})
                    .as_object()
                    .unwrap(),
                1000.0
            ),
            Err((
                "usage_recovery_budget_changed".to_owned(),
                "Check the new budget again.".to_owned()
            ))
        );

        let confirmed = build_confirmed_recovery(
            source.as_object().unwrap(),
            ready_preview.as_object().unwrap(),
            plan_cfg,
            "complete task",
            json!({"expectedProjectionRevision": 5, "budget": ready_preview["budget"]})
                .as_object()
                .unwrap(),
            1000.0,
        )
        .unwrap();
        assert_eq!(confirmed["config"]["executionLimits"]["max_tokens"], 20000);
        assert_eq!(confirmed["config"]["executionLimits"]["max_tool_calls"], 15);
        assert_eq!(confirmed["config"]["executionLimits"]["deadline"], 1090.0);
        assert_eq!(
            confirmed["projection"]["usageRecovery"]["sourceTurnId"],
            "t1"
        );
        assert_eq!(
            confirmed["projection"]["usageRecovery"]["sourceProjectionRevision"],
            5
        );
        assert!(confirmed["projection"]["content"]
            .as_str()
            .unwrap()
            .contains("complete task"));
    }
}
