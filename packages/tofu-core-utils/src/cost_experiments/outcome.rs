//! Outcome construction and task-result row projection for `cost_experiments`.

#[cfg(test)]
use serde_json::Map;
use serde_json::{json, Value};

use crate::error::CoreUtilsResult;

#[cfg(test)]
use super::{f64_opt_to_json, optional_number, py_str_or_empty, safe_number};
use super::{py_str_from_value, py_truthy, safe_int};

#[cfg(test)]
const ALLOWED_ASSIGNMENT_KEYS: &[&str] = &[
    "contractVersion",
    "experimentId",
    "experiment_id",
    "specDigest",
    "assignmentUnit",
    "assignmentAlgorithm",
    "subjectDigest",
    "status",
    "exposureStatus",
    "exposedAt",
    "arm",
    "reason",
    "strategy",
    "policy",
];

fn first_truthy<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    for val in values.iter().flatten() {
        if py_truthy(val) {
            return Some(*val);
        }
    }
    None
}

#[cfg(test)]
fn benchmark_assignment(task: Option<&Map<String, Value>>) -> Option<Map<String, Value>> {
    let task_map = task?;
    let empty = Map::new();
    let cfg = task_map
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let benchmark = first_truthy(&[
        task_map.get("_benchmark"),
        task_map.get("benchmark"),
        cfg.get("benchmark"),
    ])?
    .as_object()?;
    if benchmark.is_empty() {
        return None;
    }
    let exp_id = first_truthy(&[benchmark.get("runId"), benchmark.get("experimentId")])
        .map(py_str_from_value)
        .unwrap_or_else(|| "benchmark-v1".to_owned());
    let arm = first_truthy(&[benchmark.get("experimentArm")])
        .map(py_str_from_value)
        .unwrap_or_else(|| "benchmark".to_owned());
    let mut out = Map::new();
    out.insert("experiment_id".into(), Value::String(exp_id));
    out.insert("assignmentUnit".into(), Value::String("task".into()));
    out.insert("status".into(), Value::String("assigned".into()));
    out.insert("arm".into(), Value::String(arm));
    Some(out)
}

#[cfg(test)]
fn precise_cost(cost: &Map<String, Value>, usd: bool) -> Option<f64> {
    let (keys, total_key): ([&str; 4], &str) = if usd {
        (
            [
                "inputCostUsd",
                "outputCostUsd",
                "cacheWriteCostUsd",
                "cacheReadCostUsd",
            ],
            "costUsd",
        )
    } else {
        (
            [
                "inputCostCny",
                "outputCostCny",
                "cacheWriteCostCny",
                "cacheReadCostCny",
            ],
            "costCny",
        )
    };
    if keys.iter().any(|k| cost.contains_key(*k)) {
        let mut sum = 0.0_f64;
        let mut all_present = true;
        for k in keys {
            if let Some(v) = safe_number(cost.get(k)) {
                sum += v;
            } else {
                all_present = false;
                break;
            }
        }
        if all_present {
            return Some(sum);
        }
    }
    safe_number(cost.get(total_key))
}

#[cfg(test)]
fn public_price_values(value: Option<&Value>) -> (Option<f64>, Option<f64>) {
    let Some(v) = value else {
        return (None, None);
    };
    if v.is_null() {
        return (None, None);
    }
    if let Some(obj) = v.as_object() {
        let usd =
            safe_number(obj.get("costUsd")).or_else(|| safe_number(obj.get("publicPriceCostUsd")));
        let cny =
            safe_number(obj.get("costCny")).or_else(|| safe_number(obj.get("publicPriceCostCny")));
        return (usd, cny);
    }
    (safe_number(Some(v)), None)
}

#[cfg(test)]
fn collect_dict_rows(value: Option<&Value>) -> Vec<Value> {
    match value.and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

#[cfg(test)]
fn context_rollup(rows: &[Value]) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("contextRoundSamples".into(), Value::from(rows.len() as i64));
    for field in [
        "stablePrefixTokens",
        "toolSchemaTokens",
        "rawToolResultTokens",
        "modelToolResultTokens",
    ] {
        let total: i64 = rows
            .iter()
            .filter_map(Value::as_object)
            .map(|row| safe_int(row.get(field)))
            .sum();
        out.insert(field.into(), Value::from(total));
    }
    out
}

#[cfg(test)]
fn api_round_observations(api_rounds: &[Value], round_usage_parts: &[Value]) -> Vec<Value> {
    let empty = Map::new();
    let mut observations = Vec::new();
    for (index, api_round) in api_rounds.iter().enumerate() {
        let Some(round_map) = api_round.as_object() else {
            continue;
        };
        let usage = round_map
            .get("usage")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let parts = round_usage_parts
            .get(index)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let raw_round = safe_int(round_map.get("round"));
        let round_num = if raw_round != 0 {
            raw_round
        } else {
            (index as i64) + 1
        };
        let latency_ms = safe_int(first_truthy(&[
            round_map.get("latencyMs"),
            round_map.get("elapsedMs"),
        ]));
        let prefix_fp = first_truthy(&[
            usage.get("_wire_static"),
            usage.get("_wire_fp"),
            round_map.get("prefixFingerprint"),
        ])
        .map(py_str_from_value)
        .unwrap_or_default();

        observations.push(json!({
            "round": round_num,
            "latencyMs": latency_ms,
            "uncachedInputTokens": safe_int(parts.get("uncached")),
            "promptTokens": safe_int(parts.get("total_input")),
            "cacheReadTokens": safe_int(parts.get("cache_read")),
            "cacheWriteTokens": safe_int(parts.get("cache_write")),
            "outputTokens": safe_int(parts.get("output")),
            "reasoningTokens": safe_int(parts.get("thinking")),
            "prefixFingerprint": prefix_fp,
        }));
    }
    observations
}

#[cfg(test)]
pub(crate) fn op_build_outcome(payload: &Value) -> CoreUtilsResult<Value> {
    let task_map = payload.get("task").and_then(Value::as_object);
    let owned_assignment: Map<String, Value>;
    let assignment: &Map<String, Value> = match payload.get("assignment").and_then(Value::as_object)
    {
        Some(a) => a,
        None => match benchmark_assignment(task_map) {
            Some(b) => {
                owned_assignment = b;
                &owned_assignment
            }
            None => return Ok(Value::Null),
        },
    };

    let mut outcome = Map::new();
    for key in ALLOWED_ASSIGNMENT_KEYS {
        if let Some(val) = assignment.get(*key) {
            outcome.insert((*key).into(), val.clone());
        }
    }
    if let Some(v) = (!outcome.contains_key("experimentId"))
        .then(|| {
            outcome
                .get("experiment_id")
                .filter(|v| py_truthy(v))
                .cloned()
        })
        .flatten()
    {
        outcome.insert("experimentId".into(), v);
    }
    if let Some(v) = (!outcome.contains_key("experiment_id"))
        .then(|| {
            outcome
                .get("experimentId")
                .filter(|v| py_truthy(v))
                .cloned()
        })
        .flatten()
    {
        outcome.insert("experiment_id".into(), v);
    }
    if assignment.get("status").and_then(Value::as_str) != Some("assigned") {
        return Ok(Value::Object(outcome));
    }

    let empty = Map::new();
    let cost = payload
        .get("cost")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let usage_parts = payload
        .get("usage_parts")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    let mut total_input = safe_int(cost.get("totalInputTokens"));
    if total_input == 0 {
        total_input = safe_int(usage_parts.get("total_input"));
    }
    let uncached = if cost.get("inputTokens").is_some_and(|v| !v.is_null()) {
        safe_int(cost.get("inputTokens"))
    } else {
        safe_int(usage_parts.get("uncached"))
    };
    let output = if cost.get("outputTokens").is_some_and(|v| !v.is_null()) {
        safe_int(cost.get("outputTokens"))
    } else {
        safe_int(usage_parts.get("output"))
    };
    let cache_read = if cost.get("cacheReadTokens").is_some_and(|v| !v.is_null()) {
        safe_int(cost.get("cacheReadTokens"))
    } else {
        safe_int(usage_parts.get("cache_read"))
    };
    let cache_write = if cost.get("cacheWriteTokens").is_some_and(|v| !v.is_null()) {
        safe_int(cost.get("cacheWriteTokens"))
    } else {
        safe_int(usage_parts.get("cache_write"))
    };
    let reasoning = safe_int(usage_parts.get("thinking"));

    let model_str = py_str_or_empty(payload.get("model"));
    let provider_str = py_str_or_empty(payload.get("provider_id"));

    let explicit_source = py_str_or_empty(cost.get("pricingSource"));
    let (priced, pricing_source): (bool, String) = if !explicit_source.is_empty() {
        let is_priced =
            explicit_source != "default_estimate" && explicit_source != "qwen_default_estimate";
        (is_priced, explicit_source)
    } else if let Some(prov) = payload.get("pricing_provenance").and_then(Value::as_array) {
        let is_priced = prov.first().and_then(Value::as_bool).unwrap_or(false);
        let src = prov
            .get(1)
            .and_then(Value::as_str)
            .unwrap_or("provenance_error")
            .to_owned();
        (is_priced, src)
    } else {
        let is_priced = cost.get("costUsd").is_some_and(|v| !v.is_null());
        (is_priced, "legacy_explicit".to_owned())
    };

    let cost_usd = if priced {
        precise_cost(cost, true)
    } else {
        None
    };
    let cost_cny = if priced {
        precise_cost(cost, false)
    } else {
        None
    };

    let mut oracle_passed = payload.get("oracle_passed").and_then(Value::as_bool);
    let mut oracle_type = py_str_or_empty(payload.get("oracle_type"));
    let mut dataset = py_str_or_empty(payload.get("dataset"));
    let mut benchmark_task_id = py_str_or_empty(payload.get("benchmark_task_id"));
    let mut agent_version = py_str_or_empty(payload.get("agent_version"));
    let mut effort = py_str_or_empty(payload.get("effort"));
    let mut experiment_arm = py_str_or_empty(payload.get("experiment_arm"));
    let mut public_price_cost = payload.get("public_price_cost").filter(|v| !v.is_null());
    let mut context_rounds = payload.get("context_rounds").filter(|v| py_truthy(v));
    let mut compaction_events = payload.get("compaction_events").filter(|v| py_truthy(v));
    let mut tool_exposure = payload.get("tool_exposure").filter(|v| py_truthy(v));
    let mut mcp_searches = safe_int(payload.get("mcp_searches"));
    let mut mcp_search_misses = safe_int(payload.get("mcp_search_misses"));
    let mut evidence_archives = payload.get("evidence_archives").filter(|v| py_truthy(v));
    let mut infrastructure_error: Option<String> = payload
        .get("infrastructure_error")
        .filter(|v| !v.is_null())
        .map(py_str_from_value);

    if let Some(tmap) = task_map {
        let task_cfg = tmap
            .get("config")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let benchmark = first_truthy(&[
            tmap.get("_benchmark"),
            tmap.get("benchmark"),
            task_cfg.get("benchmark"),
        ])
        .and_then(Value::as_object)
        .unwrap_or(&empty);

        if oracle_passed.is_none() {
            oracle_passed = benchmark.get("oraclePassed").and_then(Value::as_bool);
        }
        if oracle_type.is_empty() {
            oracle_type = py_str_or_empty(benchmark.get("oracleType"));
        }
        if dataset.is_empty() {
            dataset = py_str_or_empty(benchmark.get("dataset"));
        }
        if benchmark_task_id.is_empty() {
            benchmark_task_id = first_truthy(&[
                benchmark.get("taskId"),
                benchmark.get("task_id"),
                tmap.get("id"),
            ])
            .map(py_str_from_value)
            .unwrap_or_default();
        }
        if agent_version.is_empty() {
            agent_version =
                first_truthy(&[benchmark.get("agentVersion"), tmap.get("agentVersion")])
                    .map(py_str_from_value)
                    .unwrap_or_default();
        }
        if effort.is_empty() {
            effort = first_truthy(&[
                benchmark.get("effort"),
                task_cfg.get("reasoning_effort"),
                task_cfg.get("thinkingDepth"),
                tmap.get("thinkingDepth"),
                task_cfg.get("effort"),
            ])
            .map(py_str_from_value)
            .unwrap_or_default();
        }
        if experiment_arm.is_empty() {
            experiment_arm = first_truthy(&[benchmark.get("experimentArm"), assignment.get("arm")])
                .map(py_str_from_value)
                .unwrap_or_default();
        }
        if public_price_cost.is_none() {
            public_price_cost = first_truthy(&[
                tmap.get("_publicPriceCost"),
                benchmark.get("publicPriceCost"),
            ]);
        }
        if context_rounds.is_none() {
            context_rounds = tmap.get("_contextTelemetryRounds").filter(|v| py_truthy(v));
        }
        if compaction_events.is_none() {
            compaction_events = tmap
                .get("_contextCompactionEvents")
                .filter(|v| py_truthy(v));
        }
        if tool_exposure.is_none() {
            tool_exposure = tmap.get("_toolExposureTelemetry").filter(|v| py_truthy(v));
        }
        if mcp_searches == 0 {
            mcp_searches = safe_int(tmap.get("_mcpSearchCount"));
        }
        if mcp_search_misses == 0 {
            mcp_search_misses = safe_int(tmap.get("_mcpSearchMissCount"));
        }
        if evidence_archives.is_none() {
            evidence_archives = tmap
                .get("_contextEvidenceArchives")
                .filter(|v| py_truthy(v));
        }
        if infrastructure_error.is_none() {
            infrastructure_error = tmap
                .get("_infrastructureError")
                .filter(|v| !v.is_null())
                .map(py_str_from_value);
        }
    }

    let (public_cost_usd, public_cost_cny) = public_price_values(public_price_cost);
    let public_cost_dict = public_price_cost
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let context_rows = collect_dict_rows(context_rounds);
    let context_metrics = context_rollup(&context_rows);
    let compaction_rows = collect_dict_rows(compaction_events);
    let evidence_rows = collect_dict_rows(evidence_archives);
    let compaction_count = safe_int(payload.get("compactions")).max(compaction_rows.len() as i64);

    let api_rounds_slice: &[Value] = payload
        .get("api_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let round_usage_slice: &[Value] = payload
        .get("round_usage_parts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let finish = py_str_or_empty(payload.get("finish_reason"));
    let has_error = payload
        .get("has_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_error_finish = matches!(
        finish.as_str(),
        "error"
            | "aborted"
            | "content_filter"
            | "premature_close"
            | "abnormal_stop"
            | "budget_exceeded"
    );
    let terminal_without_error = !has_error && !is_error_finish;

    let mut metrics = Map::new();
    metrics.insert("costUsd".into(), f64_opt_to_json(cost_usd));
    metrics.insert("costCny".into(), f64_opt_to_json(cost_cny));
    metrics.insert("actualCostUsd".into(), f64_opt_to_json(cost_usd));
    metrics.insert("actualCostCny".into(), f64_opt_to_json(cost_cny));
    metrics.insert(
        "publicPriceCostUsd".into(),
        f64_opt_to_json(public_cost_usd),
    );
    metrics.insert(
        "publicPriceCostCny".into(),
        f64_opt_to_json(public_cost_cny),
    );
    metrics.insert(
        "actualInputCostUsd".into(),
        f64_opt_to_json(if priced {
            optional_number(cost, "inputCostUsd")
        } else {
            None
        }),
    );
    metrics.insert(
        "actualOutputCostUsd".into(),
        f64_opt_to_json(if priced {
            optional_number(cost, "outputCostUsd")
        } else {
            None
        }),
    );
    metrics.insert(
        "actualCacheReadCostUsd".into(),
        f64_opt_to_json(if priced {
            optional_number(cost, "cacheReadCostUsd")
        } else {
            None
        }),
    );
    metrics.insert(
        "actualCacheWriteCostUsd".into(),
        f64_opt_to_json(if priced {
            optional_number(cost, "cacheWriteCostUsd")
        } else {
            None
        }),
    );
    metrics.insert(
        "publicPriceCacheWriteCostUsd".into(),
        f64_opt_to_json(optional_number(public_cost_dict, "cacheWriteCostUsd")),
    );
    metrics.insert("pricingSource".into(), Value::String(pricing_source));
    metrics.insert(
        "cacheSavingsUsd".into(),
        f64_opt_to_json(safe_number(cost.get("cacheSavingsUsd"))),
    );
    metrics.insert("promptTokens".into(), Value::from(total_input));
    metrics.insert("uncachedInputTokens".into(), Value::from(uncached));
    metrics.insert("outputTokens".into(), Value::from(output));
    metrics.insert("reasoningTokens".into(), Value::from(reasoning));
    metrics.insert("cacheReadTokens".into(), Value::from(cache_read));
    metrics.insert("cacheWriteTokens".into(), Value::from(cache_write));
    metrics.insert("rounds".into(), Value::from(api_rounds_slice.len() as i64));
    for (k, v) in context_metrics {
        metrics.insert(k, v);
    }

    let mut quality = Map::new();
    quality.insert(
        "terminalWithoutError".into(),
        Value::Bool(terminal_without_error),
    );
    quality.insert("finishReason".into(), Value::String(finish));
    quality.insert("compactions".into(), Value::from(compaction_count));
    if let Some(passed) = oracle_passed {
        quality.insert("oraclePassed".into(), Value::Bool(passed));
    }
    if !oracle_type.is_empty() {
        quality.insert("oracleType".into(), Value::String(oracle_type));
    }
    if let Some(infra_err) = infrastructure_error {
        quality.insert("infrastructureError".into(), Value::String(infra_err));
    }

    let tool_exposure_val = tool_exposure
        .and_then(Value::as_object)
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| Value::Object(Map::new()));

    let mut telemetry = Map::new();
    telemetry.insert("roundContext".into(), Value::Array(context_rows));
    telemetry.insert(
        "apiRounds".into(),
        Value::Array(api_round_observations(api_rounds_slice, round_usage_slice)),
    );
    telemetry.insert("compactions".into(), Value::Array(compaction_rows));
    telemetry.insert("toolExposure".into(), tool_exposure_val);
    telemetry.insert("mcpSearches".into(), Value::from(mcp_searches));
    telemetry.insert("mcpSearchMisses".into(), Value::from(mcp_search_misses));
    telemetry.insert("evidenceArchives".into(), Value::Array(evidence_rows));

    let completed_at = payload
        .get("completed_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    outcome.insert("completedAt".into(), Value::from(completed_at));
    outcome.insert(
        "latencyMs".into(),
        Value::from(safe_int(payload.get("elapsed_ms"))),
    );
    outcome.insert("model".into(), Value::String(model_str));
    outcome.insert("provider_id".into(), Value::String(provider_str));
    outcome.insert("metrics".into(), Value::Object(metrics));
    outcome.insert("quality".into(), Value::Object(quality));
    outcome.insert("telemetry".into(), Value::Object(telemetry));

    for (key, value) in [
        ("dataset", dataset),
        ("taskId", benchmark_task_id),
        ("agentVersion", agent_version),
        ("effort", effort),
        ("experimentArm", experiment_arm),
    ] {
        if !value.is_empty() {
            outcome.insert(key.into(), Value::String(value));
        }
    }

    Ok(Value::Object(outcome))
}

pub(crate) fn op_task_outcome_report_rows(payload: &Value) -> CoreUtilsResult<Value> {
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut items: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();
    let mut invalid: i64 = 0;

    for (index, record) in records.iter().enumerate() {
        let Some(rec_map) = record.as_object() else {
            invalid += 1;
            continue;
        };
        let parsed_outcome: Option<Value> = match rec_map.get("outcome") {
            Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                Ok(Value::Object(obj)) if !obj.is_empty() => Some(Value::Object(obj)),
                Ok(_) => {
                    invalid += 1;
                    continue;
                }
                Err(err) => {
                    invalid += 1;
                    warnings.push(Value::String(format!(
                        "[CostExperiment] report skipped malformed outcome record: {err}"
                    )));
                    continue;
                }
            },
            Some(Value::Object(obj)) if !obj.is_empty() => None,
            _ => {
                invalid += 1;
                continue;
            }
        };
        let conv_id = first_truthy(&[rec_map.get("conv_id"), rec_map.get("task_id")])
            .map(py_str_from_value)
            .unwrap_or_default();
        let completed_at = safe_int(rec_map.get("completed_at"));
        items.push(json!({
            "id": conv_id,
            "updated_at": completed_at,
            "source_index": index,
            "parsed_outcome": parsed_outcome,
        }));
    }

    Ok(json!({
        "items": items,
        "invalid": invalid,
        "warnings": warnings,
    }))
}
