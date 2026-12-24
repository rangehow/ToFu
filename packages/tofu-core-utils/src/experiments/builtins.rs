//! Built-in context-cost and long-agent experiment definitions, policies, strategies, and metrics.

use std::collections::HashSet;

use serde_json::{json, Map, Number, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::contracts::py_truthy;

pub const CONTEXT_COST_PLUGIN_ID: &str = "tofu.context-cost";
pub const CONTEXT_COST_PLUGIN_VERSION: &str = "2.0.0";
pub const LONG_AGENT_PLUGIN_ID: &str = "tofu.long-agent-v2";
pub const LONG_AGENT_PLUGIN_VERSION: &str = "3.0.0";

const COMBINED_REQUIRED_WINNERS: &[&str] = &[
    "prompt_lean_kimi",
    "tool_surface_v2",
    "tool_result_v2",
    "context_budget_v2",
    "orchestration_v2",
];

const PROMPT_ABLATION_STRATEGIES: &[&str] = &[
    "prompt_ablate_url",
    "prompt_ablate_safety",
    "prompt_ablate_tools",
    "prompt_ablate_output",
    "prompt_ablate_autonomy",
];

const LONG_AGENT_CONFLICT_FIELDS: &[(&str, &str)] = &[
    ("responses", "promptProfile"),
    ("tools", "schemaBudgetTokens"),
    ("tools", "resultEnvelope"),
    ("context", "globalBudgetTokens"),
    ("compaction", "strategy"),
    ("orchestration", "policy"),
];

fn context_cost_policy(strategy_id: &str) -> Option<Value> {
    match strategy_id {
        "control" => Some(json!({"mcpToolExposure": "inline"})),
        "optimized" => Some(json!({"mcpToolExposure": "auto"})),
        _ => None,
    }
}

fn long_agent_candidate(
    prompt_profile: &str,
    schema_budget_tokens: i64,
    result_envelope: &str,
    context_budget_tokens: i64,
    compaction_strategy: &str,
    orchestration_policy: &str,
) -> Value {
    json!({
        "promptProfile": prompt_profile,
        "schemaBudgetTokens": schema_budget_tokens,
        "resultEnvelope": result_envelope,
        "contextBudgetTokens": context_budget_tokens,
        "compactionStrategy": compaction_strategy,
        "orchestrationPolicy": orchestration_policy,
    })
}

fn long_agent_policies_map() -> Map<String, Value> {
    let mut map = Map::with_capacity(14);
    let entries: [(&str, Value); 14] = [
        (
            "control",
            long_agent_candidate("full", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "prompt_lean_kimi",
            long_agent_candidate("lean", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "tool_surface_v2",
            long_agent_candidate("full", 4_000, "legacy", 0, "unified", "v1"),
        ),
        (
            "tool_result_v2",
            long_agent_candidate("full", 0, "v2", 0, "unified", "v1"),
        ),
        (
            "context_budget_64k_v2",
            long_agent_candidate("full", 0, "legacy", 64_000, "unified", "v1"),
        ),
        (
            "context_budget_v2",
            long_agent_candidate("full", 0, "legacy", 96_000, "unified", "v1"),
        ),
        (
            "context_budget_128k_v2",
            long_agent_candidate("full", 0, "legacy", 128_000, "unified", "v1"),
        ),
        (
            "orchestration_v2",
            long_agent_candidate("full", 0, "legacy", 0, "unified", "v2"),
        ),
        (
            "prompt_ablate_url",
            long_agent_candidate("lean_no_url", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "prompt_ablate_safety",
            long_agent_candidate("lean_no_safety", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "prompt_ablate_tools",
            long_agent_candidate("lean_no_tools", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "prompt_ablate_output",
            long_agent_candidate("lean_no_output", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "prompt_ablate_autonomy",
            long_agent_candidate("lean_no_autonomy", 0, "legacy", 0, "unified", "v1"),
        ),
        (
            "combined_v2",
            long_agent_candidate("lean", 4_000, "v2", 96_000, "unified", "v2"),
        ),
    ];
    for (name, policy) in entries {
        map.insert(name.to_owned(), policy);
    }
    map
}

fn json_values_py_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(fx), Some(fy)) => fx == fy,
            _ => x == y,
        },
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| json_values_py_equal(x, y))
        }
        (Value::Object(xm), Value::Object(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .all(|(k, xv)| ym.get(k).is_some_and(|yv| json_values_py_equal(xv, yv)))
        }
        _ => false,
    }
}

/// Return all static built-in plugin metadata, schemas, and policy tables.
pub fn builtin_defs() -> Value {
    let long_policies = long_agent_policies_map();
    let long_control = long_policies.get("control").cloned().unwrap_or(Value::Null);
    json!({
        "contextCost": {
            "pluginId": CONTEXT_COST_PLUGIN_ID,
            "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            "description": "MCP context exposure experiment under shared window safety",
            "controlPolicy": context_cost_policy("control").unwrap_or(Value::Null),
            "optimizedPolicy": context_cost_policy("optimized").unwrap_or(Value::Null),
            "strategySchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "mcpToolExposure": {"enum": ["inline", "auto"]},
                },
            },
            "strategies": [
                {
                    "id": "control",
                    "description": "Inline MCP schemas and window-safety-only compaction",
                },
                {
                    "id": "optimized",
                    "description": "On-demand MCP disclosure and window-safety-only compaction",
                },
            ],
            "metrics": [
                {
                    "id": "cost.usd",
                    "description": "Provider-priced USD cost per assignment unit",
                    "unit": "usd",
                    "direction": "decrease",
                },
                {
                    "id": "quality.oracle_passed",
                    "description": "Semantic task oracle",
                    "unit": "boolean",
                    "direction": "increase",
                },
                {
                    "id": "latency.ms",
                    "description": "End-to-end task latency",
                    "unit": "milliseconds",
                    "direction": "guardrail",
                },
                {
                    "id": "health.terminal_without_error",
                    "description": "Operational completion proxy",
                    "unit": "boolean",
                    "direction": "guardrail",
                },
            ],
            "analyzer": {
                "id": "clustered-bootstrap-v1",
                "description": "Conversation-clustered fixed-horizon promotion analysis",
            },
        },
        "longAgent": {
            "pluginId": LONG_AGENT_PLUGIN_ID,
            "pluginVersion": LONG_AGENT_PLUGIN_VERSION,
            "description": "Long-agent context, tools, prompt, and orchestration arms",
            "combinedRequiredWinners": COMBINED_REQUIRED_WINNERS,
            "promptAblationStrategies": PROMPT_ABLATION_STRATEGIES,
            "controlPolicy": long_control,
            "policies": Value::Object(long_policies),
            "strategySchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            },
        },
    })
}

fn require_int_field(map: &Map<String, Value>, field: &str) -> CoreUtilsResult<i64> {
    map.get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| CoreUtilsError::value_error(format!("{field} must be an integer")))
}

/// Build the raw authored `context_cost_spec` payload before registry resolution.
pub fn build_context_cost_raw_spec(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "context_cost_spec payload must be an object",
        ));
    };
    let experiment_id = map.get("experiment_id").cloned().unwrap_or(Value::Null);
    let traffic_percent = require_int_field(map, "traffic_percent")?;
    let treatment_percent = require_int_field(map, "treatment_percent")?;
    let minimum_sample_size = require_int_field(map, "minimum_sample_size")?;

    let treatment_bps = treatment_percent * 100;
    let control_bps = 10_000 - treatment_bps;
    let Some(min_positive) = [control_bps, treatment_bps]
        .into_iter()
        .filter(|&a| a > 0)
        .min()
    else {
        return Err(CoreUtilsError::value_error(
            "at least one arm allocation must be positive",
        ));
    };
    let assignment_horizon =
        (((minimum_sample_size as f64) * 20_000.0) / (min_positive as f64)).ceil() as i64;

    Ok(json!({
        "experimentId": experiment_id,
        "assignmentUnit": "conversation",
        "enrollmentBps": traffic_percent * 100,
        "arms": [
            {
                "id": "control",
                "allocationBps": control_bps,
                "strategy": {
                    "pluginId": CONTEXT_COST_PLUGIN_ID,
                    "strategyId": "control",
                    "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
                    "config": context_cost_policy("control").unwrap_or(Value::Null),
                },
            },
            {
                "id": "optimized",
                "allocationBps": treatment_bps,
                "strategy": {
                    "pluginId": CONTEXT_COST_PLUGIN_ID,
                    "strategyId": "optimized",
                    "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
                    "config": context_cost_policy("optimized").unwrap_or(Value::Null),
                },
            },
        ],
        "metrics": [
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "cost.usd",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "quality.oracle_passed",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "latency.ms",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "health.terminal_without_error",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
        ],
        "primaryMetric": {
            "pluginId": CONTEXT_COST_PLUGIN_ID,
            "metricId": "cost.usd",
        },
        "analyzer": {
            "pluginId": CONTEXT_COST_PLUGIN_ID,
            "analyzerId": "clustered-bootstrap-v1",
            "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
        },
        "analysis": {
            "minimumSampleSizePerArm": minimum_sample_size,
            "maximumAssignmentUnits": assignment_horizon,
            "minimumPricingCoverage": 1.0,
            "confidence": 0.95,
            "srmAlpha": 0.001,
            "qualityNoninferiorityMargin": 0.05,
            "maximumLatencyRegressionRatio": 1.2,
            "stoppingRule": "fixed_horizon",
        },
    }))
}

/// Build the raw authored `long_agent_spec` payload with single-factor & `combined_v2` guards.
pub fn build_long_agent_raw_spec(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "long_agent_spec payload must be an object",
        ));
    };
    let experiment_id = map.get("experiment_id").cloned().unwrap_or(Value::Null);
    let candidate_strategy = map
        .get("candidate_strategy")
        .and_then(Value::as_str)
        .unwrap_or("");
    let enrollment_percent = require_int_field(map, "enrollment_percent")?;
    let minimum_sample_size = require_int_field(map, "minimum_sample_size")?;

    let policies = long_agent_policies_map();
    if candidate_strategy == "control" || !policies.contains_key(candidate_strategy) {
        return Err(CoreUtilsError::value_error(
            "candidate_strategy must name a long-agent candidate",
        ));
    }
    if !(1..=100).contains(&enrollment_percent) {
        return Err(CoreUtilsError::value_error(
            "enrollment_percent must be between 1 and 100",
        ));
    }
    if minimum_sample_size < 2 {
        return Err(CoreUtilsError::value_error(
            "minimum_sample_size must be at least 2 per arm",
        ));
    }
    if candidate_strategy == "combined_v2" {
        let winners: HashSet<&str> = map
            .get("independently_winning")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut missing: Vec<&str> = COMBINED_REQUIRED_WINNERS
            .iter()
            .copied()
            .filter(|req| !winners.contains(req))
            .collect();
        if !missing.is_empty() {
            missing.sort_unstable();
            return Err(CoreUtilsError::value_error(format!(
                "combined_v2 requires independently winning mechanisms: {}",
                missing.join(", ")
            )));
        }
    }

    let horizon = 4_i64.max(minimum_sample_size * 2);
    let baseline_strategy = if PROMPT_ABLATION_STRATEGIES.contains(&candidate_strategy) {
        "prompt_lean_kimi"
    } else {
        "control"
    };
    let baseline_policy = policies
        .get(baseline_strategy)
        .cloned()
        .unwrap_or(Value::Null);
    let candidate_policy = policies
        .get(candidate_strategy)
        .cloned()
        .unwrap_or(Value::Null);

    Ok(json!({
        "experimentId": experiment_id,
        "assignmentUnit": "conversation",
        "enrollmentBps": enrollment_percent * 100,
        "arms": [
            {
                "id": "control",
                "allocationBps": 5_000,
                "strategy": {
                    "pluginId": LONG_AGENT_PLUGIN_ID,
                    "strategyId": baseline_strategy,
                    "pluginVersion": LONG_AGENT_PLUGIN_VERSION,
                    "config": baseline_policy,
                },
            },
            {
                "id": candidate_strategy,
                "allocationBps": 5_000,
                "strategy": {
                    "pluginId": LONG_AGENT_PLUGIN_ID,
                    "strategyId": candidate_strategy,
                    "pluginVersion": LONG_AGENT_PLUGIN_VERSION,
                    "config": candidate_policy,
                },
            },
        ],
        "metrics": [
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "cost.usd",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "quality.oracle_passed",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "latency.ms",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
            {
                "pluginId": CONTEXT_COST_PLUGIN_ID,
                "metricId": "health.terminal_without_error",
                "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
            },
        ],
        "primaryMetric": {
            "pluginId": CONTEXT_COST_PLUGIN_ID,
            "metricId": "cost.usd",
        },
        "analyzer": {
            "pluginId": CONTEXT_COST_PLUGIN_ID,
            "analyzerId": "clustered-bootstrap-v1",
            "pluginVersion": CONTEXT_COST_PLUGIN_VERSION,
        },
        "analysis": {
            "minimumSampleSizePerArm": minimum_sample_size,
            "maximumAssignmentUnits": horizon,
            "minimumPricingCoverage": 1.0,
            "confidence": 0.95,
            "srmAlpha": 0.001,
            "qualityNoninferiorityMargin": 0.03,
            "maximumLatencyRegressionRatio": 0.85,
            "stoppingRule": "fixed_horizon",
        },
    }))
}

/// Execute context-cost strategy `resolve`, `conflict`, or `apply`.
pub fn context_cost_strategy_op(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "context_cost_strategy_op payload must be an object",
        ));
    };
    let action = map.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "resolve" => {
            let strategy_id = map.get("strategy_id").and_then(Value::as_str).unwrap_or("");
            let expected = context_cost_policy(strategy_id).ok_or_else(|| {
                CoreUtilsError::value_error(format!("unknown context-cost strategy: {strategy_id}"))
            })?;
            let supplied = map
                .get("raw")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !supplied.is_empty() && !json_values_py_equal(&Value::Object(supplied), &expected) {
                return Err(CoreUtilsError::value_error(
                    "context-cost arm policy is fixed by its plugin version",
                ));
            }
            Ok(expected)
        }
        "conflict" => {
            let has_override = map
                .get("config")
                .and_then(Value::as_object)
                .is_some_and(|cfg| cfg.contains_key("mcpToolExposure"));
            if has_override {
                Ok(Value::String("request_override".to_owned()))
            } else {
                Ok(Value::Null)
            }
        }
        "apply" => {
            let mut updated = map
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| CoreUtilsError::type_error("config must be an object"))?;
            let exposure = map
                .get("policy")
                .and_then(Value::as_object)
                .and_then(|p| p.get("mcpToolExposure"))
                .ok_or_else(|| CoreUtilsError::key_error("mcpToolExposure"))?;
            let exposure_str = match exposure {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            updated.insert("mcpToolExposure".into(), Value::String(exposure_str));
            Ok(Value::Object(updated))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown context-cost strategy action: {action}"
        ))),
    }
}

fn clone_sub_object(parent: &Map<String, Value>, key: &str) -> CoreUtilsResult<Map<String, Value>> {
    match parent.get(key) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(v) if !py_truthy(Some(v)) => Ok(Map::new()),
        Some(Value::Object(obj)) => Ok(obj.clone()),
        _ => Err(CoreUtilsError::type_error(format!(
            "{key} must be an object"
        ))),
    }
}

fn policy_int(policy: &Map<String, Value>, key: &str) -> CoreUtilsResult<i64> {
    let val = policy
        .get(key)
        .ok_or_else(|| CoreUtilsError::key_error(key))?;
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(f) = n.as_f64() {
                Ok(f.trunc() as i64)
            } else {
                Err(CoreUtilsError::value_error(format!(
                    "{key} must be an integer"
                )))
            }
        }
        Value::Bool(b) => Ok(i64::from(*b)),
        _ => Err(CoreUtilsError::value_error(format!(
            "{key} must be an integer"
        ))),
    }
}

/// Execute long-agent strategy `resolve`, `conflict`, or `apply`.
pub fn long_agent_strategy_op(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "long_agent_strategy_op payload must be an object",
        ));
    };
    let action = map.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "resolve" => {
            let strategy_id = map.get("strategy_id").and_then(Value::as_str).unwrap_or("");
            let policies = long_agent_policies_map();
            let expected = policies.get(strategy_id).cloned().ok_or_else(|| {
                CoreUtilsError::value_error(format!("unknown long-agent strategy: {strategy_id}"))
            })?;
            let supplied = map
                .get("raw")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !supplied.is_empty() && !json_values_py_equal(&Value::Object(supplied), &expected) {
                return Err(CoreUtilsError::value_error(
                    "long-agent arm policy is fixed by plugin version",
                ));
            }
            Ok(expected)
        }
        "conflict" => {
            let Some(cfg) = map.get("config").and_then(Value::as_object) else {
                return Ok(Value::Null);
            };
            for &(owner, field) in LONG_AGENT_CONFLICT_FIELDS {
                if cfg
                    .get(owner)
                    .and_then(Value::as_object)
                    .is_some_and(|sub| sub.contains_key(field))
                {
                    return Ok(Value::String("request_override".to_owned()));
                }
                let dotted = format!("{owner}.{field}");
                if cfg.contains_key(&dotted) {
                    return Ok(Value::String("request_override".to_owned()));
                }
            }
            Ok(Value::Null)
        }
        "apply" => {
            let mut updated = map
                .get("config")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| CoreUtilsError::type_error("config must be an object"))?;
            let policy = map
                .get("policy")
                .and_then(Value::as_object)
                .ok_or_else(|| CoreUtilsError::type_error("policy must be an object"))?;

            let mut responses = clone_sub_object(&updated, "responses")?;
            let mut tools = clone_sub_object(&updated, "tools")?;
            let mut context = clone_sub_object(&updated, "context")?;
            let mut compaction = clone_sub_object(&updated, "compaction")?;
            let mut orchestration = clone_sub_object(&updated, "orchestration")?;

            responses.insert(
                "promptProfile".into(),
                policy
                    .get("promptProfile")
                    .cloned()
                    .ok_or_else(|| CoreUtilsError::key_error("promptProfile"))?,
            );
            tools.insert(
                "schemaBudgetTokens".into(),
                Value::Number(policy_int(policy, "schemaBudgetTokens")?.into()),
            );
            tools.insert(
                "resultEnvelope".into(),
                policy
                    .get("resultEnvelope")
                    .cloned()
                    .ok_or_else(|| CoreUtilsError::key_error("resultEnvelope"))?,
            );
            context.insert(
                "globalBudgetTokens".into(),
                Value::Number(policy_int(policy, "contextBudgetTokens")?.into()),
            );
            compaction.insert(
                "strategy".into(),
                policy
                    .get("compactionStrategy")
                    .cloned()
                    .ok_or_else(|| CoreUtilsError::key_error("compactionStrategy"))?,
            );
            orchestration.insert(
                "policy".into(),
                policy
                    .get("orchestrationPolicy")
                    .cloned()
                    .ok_or_else(|| CoreUtilsError::key_error("orchestrationPolicy"))?,
            );

            updated.insert("responses".into(), Value::Object(responses));
            updated.insert("tools".into(), Value::Object(tools));
            updated.insert("context".into(), Value::Object(context));
            updated.insert("compaction".into(), Value::Object(compaction));
            updated.insert("orchestration".into(), Value::Object(orchestration));
            Ok(Value::Object(updated))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown long-agent strategy action: {action}"
        ))),
    }
}

fn nested_field<'a>(
    outcome: &'a Map<String, Value>,
    section: &str,
    field: &str,
) -> Option<&'a Value> {
    outcome.get(section)?.as_object()?.get(field)
}

fn optional_number(value: Option<&Value>) -> Value {
    let parsed = match value {
        None | Some(Value::Null) | Some(Value::Bool(_)) => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    parsed
        .filter(|f| f.is_finite())
        .and_then(Number::from_f64)
        .map_or(Value::Null, Value::Number)
}

/// Extract one built-in context-cost outcome metric value.
pub fn context_cost_extract_metric(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(map) = payload.as_object() else {
        return Err(CoreUtilsError::value_error(
            "metric extraction payload must be an object",
        ));
    };
    let metric_id = map.get("metric_id").and_then(Value::as_str).unwrap_or("");
    let Some(outcome) = map.get("outcome").and_then(Value::as_object) else {
        return Err(CoreUtilsError::type_error("outcome must be an object"));
    };
    match metric_id {
        "cost.usd" => Ok(optional_number(nested_field(outcome, "metrics", "costUsd"))),
        "quality.oracle_passed" => Ok(nested_field(outcome, "quality", "oraclePassed")
            .cloned()
            .unwrap_or(Value::Null)),
        "latency.ms" => Ok(optional_number(outcome.get("latencyMs"))),
        "health.terminal_without_error" => {
            Ok(nested_field(outcome, "quality", "terminalWithoutError")
                .cloned()
                .unwrap_or(Value::Null))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown context-cost metric_id: {metric_id}"
        ))),
    }
}
