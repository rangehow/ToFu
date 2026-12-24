//! Row scanning, cohort/horizon aggregation, metric comparison, and report
//! assembly for `cost_experiments`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;

use super::{
    bad_request, f64_opt_to_json, f64_to_json, optional_number, py_round, py_str_from_value,
    py_str_or_empty, py_truthy, rounded_ratio, safe_int, safe_number,
};

const METHODOLOGY: &str = concat!(
    "The first terminal exposure is the frozen observation for each ",
    "assignment unit; deterministic clustered ",
    "bootstrap intervals over the precommitted first assignment ",
    "horizon and an SRM diagnostic. Enrollment must be irreversibly ",
    "sealed before promotion. Provider-reported ",
    "usage uses persisted price snapshots; missing prices are never ",
    "zero and block promotion. terminalWithoutError is operational ",
    "health only; semantic non-inferiority requires oraclePassed. ",
    "Truncation, malformed rows, unverified exposure, or mixed spec ",
    "digests invalidate the decision."
);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct OrderKey(i64, i64, String, String);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ArmScanState {
    turns: i64,
    public_priced_turns: i64,
    total_public_price_cost_usd: f64,
    total_public_price_cost_cny: f64,
    total_actual_cache_write_cost_usd: f64,
    total_public_price_cache_write_cost_usd: f64,
    actual_cache_write_cost_samples: i64,
    public_cache_write_cost_samples: i64,
    prompt_tokens: i64,
    uncached_input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    context_round_samples: i64,
    stable_prefix_tokens: i64,
    tool_schema_tokens: i64,
    raw_tool_result_tokens: i64,
    model_tool_result_tokens: i64,
    rounds: i64,
    compactions: i64,
    mcp_searches: i64,
    mcp_search_misses: i64,
    prefix_transitions: i64,
    prefix_mutations: i64,
    evidence_retained: i64,
    evidence_lost: i64,
    tool_exposure_samples: i64,
    available_tools: i64,
    exposed_tools: i64,
    models: BTreeMap<String, i64>,
    providers: BTreeMap<String, i64>,
    pricing_sources: BTreeMap<String, i64>,
    conversation_ids: BTreeSet<String>,
    assignment_units: BTreeSet<String>,
    pending_order_by_unit: BTreeMap<String, OrderKey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompletedOutcomeMeta {
    arm: String,
    conv_id: String,
    unit_id: String,
    order_key: OrderKey,
    cost_cny: Option<f64>,
    public_cost_usd: Option<f64>,
    fallback_cost_usd: Option<f64>,
    fallback_oracle_passed: Option<bool>,
    fallback_latency_ms: Option<f64>,
    fallback_terminal_without_error: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScanState {
    days: i64,
    invalid_rows: i64,
    unversioned_outcomes: i64,
    unverified_exposures: i64,
    pending_exposure_units: BTreeSet<String>,
    lifecycle_window_violations: i64,
    observed_spec_digests: BTreeSet<String>,
    unit_arms: BTreeMap<String, String>,
    unit_exposure_order: BTreeMap<String, OrderKey>,
    cross_arm_units: BTreeSet<String>,
    funnel_statuses: BTreeMap<String, i64>,
    control: ArmScanState,
    optimized: ArmScanState,
    completed: Vec<CompletedOutcomeMeta>,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn json_len_or_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Array(arr)) => arr.len() as i64,
        Some(Value::Object(obj)) => obj.len() as i64,
        Some(Value::String(s)) => s.chars().count() as i64,
        _ => 0,
    }
}

pub(crate) fn op_scan_experiment_rows(payload: &Value) -> CoreUtilsResult<Value> {
    let experiment_id = payload
        .get("experiment_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let raw_days = payload.get("days").and_then(Value::as_i64).unwrap_or(14);
    let days = if raw_days == 0 { 14 } else { raw_days }.clamp(1, 90);
    let analysis_start_ms = payload
        .get("analysis_start_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let analysis_sealed_ms = payload
        .get("analysis_sealed_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let source_invalid_rows = payload
        .get("source_invalid_rows")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);

    let cutoff = if analysis_start_ms > 0 {
        analysis_start_ms
    } else {
        now_ms - days * 86_400_000
    };
    let future_cap = now_ms + 86_400_000;

    let mut state = ScanState {
        days,
        invalid_rows: source_invalid_rows,
        unversioned_outcomes: 0,
        unverified_exposures: 0,
        pending_exposure_units: BTreeSet::new(),
        lifecycle_window_violations: 0,
        observed_spec_digests: BTreeSet::new(),
        unit_arms: BTreeMap::new(),
        unit_exposure_order: BTreeMap::new(),
        cross_arm_units: BTreeSet::new(),
        funnel_statuses: BTreeMap::new(),
        control: ArmScanState::default(),
        optimized: ArmScanState::default(),
        completed: Vec::new(),
    };

    let mut extract_inputs: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();
    let empty_map = Map::new();

    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for row in rows {
        let Some(row_map) = row.as_object() else {
            state.invalid_rows += 1;
            warnings.push(Value::String(
                "[CostExperiment] report skipped malformed row: row is not an object".into(),
            ));
            continue;
        };
        if row_map
            .get("__malformed_row__")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            state.invalid_rows += 1;
            warnings.push(Value::String(
                "[CostExperiment] report skipped malformed row: row is not indexable".into(),
            ));
            continue;
        }
        let parsed_messages: Vec<Value> = match row_map.get("messages") {
            Some(Value::String(raw_str)) => match serde_json::from_str::<Value>(raw_str) {
                Ok(Value::Array(arr)) => arr,
                Ok(_) => {
                    state.invalid_rows += 1;
                    warnings.push(Value::String(
                        "[CostExperiment] report skipped malformed row: messages is not a list"
                            .into(),
                    ));
                    continue;
                }
                Err(err) => {
                    state.invalid_rows += 1;
                    warnings.push(Value::String(format!(
                        "[CostExperiment] report skipped malformed row: {err}"
                    )));
                    continue;
                }
            },
            Some(Value::Array(arr)) => arr.clone(),
            _ => {
                state.invalid_rows += 1;
                warnings.push(Value::String(
                    "[CostExperiment] report skipped malformed row: messages is not a list".into(),
                ));
                continue;
            }
        };

        let conv_id = py_str_or_empty(row_map.get("id"));
        let row_updated = safe_int(row_map.get("updated_at"));

        for message in &parsed_messages {
            let Some(msg_map) = message.as_object() else {
                continue;
            };
            if msg_map.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(outcome) = msg_map.get("costExperiment").and_then(Value::as_object) else {
                continue;
            };
            let outcome_id = match outcome.get("experimentId").filter(|v| py_truthy(v)) {
                Some(v) => py_str_from_value(v),
                None => py_str_or_empty(outcome.get("experiment_id")),
            };
            if outcome_id != experiment_id {
                continue;
            }
            let raw_completed_at = safe_int(outcome.get("completedAt"));
            let completed_at = if raw_completed_at != 0 {
                raw_completed_at
            } else {
                row_updated
            };
            if completed_at < cutoff || completed_at > future_cap {
                continue;
            }
            let status = match outcome.get("status").filter(|v| py_truthy(v)) {
                Some(v) => py_str_from_value(v),
                None => "missing".to_owned(),
            };
            *state.funnel_statuses.entry(status.clone()).or_insert(0) += 1;
            if status != "assigned" {
                continue;
            }
            let Some(arm_name) = outcome
                .get("arm")
                .and_then(Value::as_str)
                .filter(|a| *a == "control" || *a == "optimized")
            else {
                state.invalid_rows += 1;
                continue;
            };

            let spec_digest = py_str_or_empty(outcome.get("specDigest"));
            if !spec_digest.is_empty() {
                state.observed_spec_digests.insert(spec_digest.clone());
            }
            if outcome.get("contractVersion").and_then(Value::as_str) != Some("tofu.experiment/v1")
                || spec_digest.is_empty()
            {
                state.unversioned_outcomes += 1;
            }

            let subject_digest = py_str_or_empty(outcome.get("subjectDigest"))
                .trim()
                .to_owned();
            let exposed_at = safe_int(outcome.get("exposedAt"));
            let exposure_in_lifecycle = (analysis_start_ms == 0 || exposed_at >= analysis_start_ms)
                && (analysis_sealed_ms == 0 || exposed_at <= analysis_sealed_ms);
            let verified_exposure = outcome.get("exposureStatus").and_then(Value::as_str)
                == Some("applied")
                && is_hex64(&subject_digest)
                && exposed_at > 0
                && exposure_in_lifecycle;
            if !verified_exposure {
                state.unverified_exposures += 1;
            }
            if exposed_at > 0 && !exposure_in_lifecycle {
                state.lifecycle_window_violations += 1;
            }

            let unit_id = if !subject_digest.is_empty() {
                subject_digest
            } else {
                conv_id.clone()
            };
            if unit_id.is_empty() {
                state.invalid_rows += 1;
                continue;
            }

            let order_key = OrderKey(
                if exposed_at != 0 {
                    exposed_at
                } else {
                    completed_at
                },
                completed_at,
                py_str_or_empty(outcome.get("taskId")),
                unit_id.clone(),
            );

            match state.unit_exposure_order.get(&unit_id) {
                Some(existing) if *existing <= order_key => {}
                _ => {
                    state
                        .unit_exposure_order
                        .insert(unit_id.clone(), order_key.clone());
                }
            }

            let prev_arm = state
                .unit_arms
                .entry(unit_id.clone())
                .or_insert_with(|| arm_name.to_owned());
            if prev_arm != arm_name {
                state.cross_arm_units.insert(unit_id.clone());
            }

            let arm = if arm_name == "control" {
                &mut state.control
            } else {
                &mut state.optimized
            };
            arm.conversation_ids.insert(conv_id.clone());
            arm.assignment_units.insert(unit_id.clone());

            if raw_completed_at <= 0 {
                state.pending_exposure_units.insert(unit_id.clone());
                match arm.pending_order_by_unit.get(&unit_id) {
                    Some(existing) if *existing <= order_key => {}
                    _ => {
                        arm.pending_order_by_unit.insert(unit_id, order_key);
                    }
                }
                continue;
            }

            arm.turns += 1;
            let metrics_opt = outcome.get("metrics").and_then(Value::as_object);
            let quality_opt = outcome.get("quality").and_then(Value::as_object);
            if metrics_opt.is_none() || quality_opt.is_none() {
                state.invalid_rows += 1;
            }
            let metrics = metrics_opt.unwrap_or(&empty_map);
            let quality = quality_opt.unwrap_or(&empty_map);

            let cost_cny = safe_number(metrics.get("costCny"));
            let public_cost_usd = optional_number(metrics, "publicPriceCostUsd");
            let public_cost_cny = optional_number(metrics, "publicPriceCostCny");
            let actual_cache_write_cost = optional_number(metrics, "actualCacheWriteCostUsd");
            let public_cache_write_cost = optional_number(metrics, "publicPriceCacheWriteCostUsd");

            if let Some(pcu) = public_cost_usd {
                arm.public_priced_turns += 1;
                arm.total_public_price_cost_usd += pcu;
                if let Some(pcc) = public_cost_cny {
                    arm.total_public_price_cost_cny += pcc;
                }
            }
            if let Some(acw) = actual_cache_write_cost {
                arm.actual_cache_write_cost_samples += 1;
                arm.total_actual_cache_write_cost_usd += acw;
            }
            if let Some(pcw) = public_cache_write_cost {
                arm.public_cache_write_cost_samples += 1;
                arm.total_public_price_cache_write_cost_usd += pcw;
            }

            arm.prompt_tokens += safe_int(metrics.get("promptTokens"));
            arm.uncached_input_tokens += safe_int(metrics.get("uncachedInputTokens"));
            arm.output_tokens += safe_int(metrics.get("outputTokens"));
            arm.reasoning_tokens += safe_int(metrics.get("reasoningTokens"));
            arm.cache_read_tokens += safe_int(metrics.get("cacheReadTokens"));
            arm.cache_write_tokens += safe_int(metrics.get("cacheWriteTokens"));
            arm.context_round_samples += safe_int(metrics.get("contextRoundSamples"));
            arm.stable_prefix_tokens += safe_int(metrics.get("stablePrefixTokens"));
            arm.tool_schema_tokens += safe_int(metrics.get("toolSchemaTokens"));
            arm.raw_tool_result_tokens += safe_int(metrics.get("rawToolResultTokens"));
            arm.model_tool_result_tokens += safe_int(metrics.get("modelToolResultTokens"));
            arm.rounds += safe_int(metrics.get("rounds"));
            arm.compactions += safe_int(quality.get("compactions"));

            let telemetry: &Map<String, Value> = match outcome.get("telemetry") {
                Some(v) if py_truthy(v) => match v.as_object() {
                    Some(t) => t,
                    None => {
                        state.invalid_rows += 1;
                        &empty_map
                    }
                },
                _ => &empty_map,
            };
            arm.mcp_searches += safe_int(telemetry.get("mcpSearches"));
            arm.mcp_search_misses += safe_int(telemetry.get("mcpSearchMisses"));

            if let Some(rc_arr) = telemetry.get("roundContext").and_then(Value::as_array) {
                let fingerprints: Vec<String> = rc_arr
                    .iter()
                    .filter_map(Value::as_object)
                    .filter_map(|r| {
                        r.get("prefixFingerprint")
                            .filter(|v| py_truthy(v))
                            .map(py_str_from_value)
                    })
                    .collect();
                if fingerprints.len() > 1 {
                    arm.prefix_transitions += (fingerprints.len() - 1) as i64;
                    arm.prefix_mutations +=
                        fingerprints.windows(2).filter(|w| w[0] != w[1]).count() as i64;
                }
            }

            if let Some(comp_arr) = telemetry.get("compactions").and_then(Value::as_array) {
                for event in comp_arr {
                    let Some(ev_map) = event.as_object() else {
                        continue;
                    };
                    arm.evidence_retained += json_len_or_zero(ev_map.get("evidenceRetained"));
                    arm.evidence_lost += json_len_or_zero(ev_map.get("evidenceLost"));
                }
            }

            if let Some(exposure) = telemetry
                .get("toolExposure")
                .and_then(Value::as_object)
                .filter(|e| !e.is_empty())
            {
                arm.tool_exposure_samples += 1;
                arm.available_tools += safe_int(exposure.get("availableTools"));
                arm.exposed_tools += safe_int(exposure.get("exposedTools"));
            }

            let model_str = py_str_or_empty(outcome.get("model"));
            if !model_str.is_empty() {
                *arm.models.entry(model_str).or_insert(0) += 1;
            }
            let provider_str = py_str_or_empty(outcome.get("provider_id"));
            if !provider_str.is_empty() {
                *arm.providers.entry(provider_str).or_insert(0) += 1;
            }
            let ps_raw = py_str_or_empty(metrics.get("pricingSource"));
            let ps_key = if ps_raw.is_empty() {
                "legacy".to_owned()
            } else {
                ps_raw
            };
            *arm.pricing_sources.entry(ps_key).or_insert(0) += 1;

            state.completed.push(CompletedOutcomeMeta {
                arm: arm_name.to_owned(),
                conv_id: conv_id.clone(),
                unit_id,
                order_key,
                cost_cny,
                public_cost_usd,
                fallback_cost_usd: safe_number(metrics.get("costUsd")),
                fallback_oracle_passed: quality.get("oraclePassed").and_then(Value::as_bool),
                fallback_latency_ms: safe_number(outcome.get("latencyMs")),
                fallback_terminal_without_error: quality
                    .get("terminalWithoutError")
                    .and_then(Value::as_bool),
            });
            extract_inputs.push(Value::Object(outcome.clone()));
        }
    }

    let state_value = serde_json::to_value(&state)
        .map_err(|e| bad_request(format!("failed to serialize scan state: {e}"), ""))?;
    Ok(json!({
        "state": state_value,
        "extract_inputs": extract_inputs,
        "warnings": warnings,
    }))
}

#[derive(Default)]
struct ConvCost {
    turns: i64,
    priced_turns: i64,
    cost_usd: f64,
}

struct FirstObs {
    order_key: OrderKey,
    cost_usd: Option<f64>,
    quality: Option<f64>,
    latency_ms: Option<f64>,
}

#[derive(Default)]
struct ArmDynamicState {
    priced_turns: i64,
    unpriced_turns: i64,
    total_cost_usd: f64,
    total_cost_cny: f64,
    latency_ms: i64,
    latency_samples: i64,
    latencies: Vec<i64>,
    terminal_without_error: i64,
    oracle_evaluated: i64,
    oracle_passed: i64,
    oracle_actual_priced: i64,
    oracle_actual_cost_usd: f64,
    oracle_public_priced: i64,
    oracle_public_price_cost_usd: f64,
    conversation_costs: BTreeMap<String, ConvCost>,
    first_observation_by_unit: BTreeMap<String, FirstObs>,
}

fn map_counts_to_json(counts: &BTreeMap<String, i64>) -> Value {
    let mut out = Map::new();
    for (k, v) in counts {
        out.insert(k.clone(), Value::from(*v));
    }
    Value::Object(out)
}

fn build_arm_outputs(
    scan: &ArmScanState,
    dyn_state: &ArmDynamicState,
    analysis_unit_ids: &BTreeSet<String>,
) -> (Value, Value, i64) {
    let turns = scan.turns;
    let priced = dyn_state.priced_turns;
    let prompt = scan.prompt_tokens;

    let mut fully_priced_conv_count: i64 = 0;
    let mut fully_priced_conv_cost = 0.0_f64;
    for cc in dyn_state.conversation_costs.values() {
        if cc.turns > 0 && cc.turns == cc.priced_turns {
            fully_priced_conv_count += 1;
            fully_priced_conv_cost += cc.cost_usd;
        }
    }

    let arm_analysis_unit_ids: Vec<&String> = scan
        .assignment_units
        .iter()
        .filter(|uid| analysis_unit_ids.contains(*uid))
        .collect();

    let mut pending_analysis_exposures: i64 = 0;
    let mut fully_priced_unit_costs: Vec<f64> = Vec::new();
    let mut quality_by_unit: Vec<f64> = Vec::new();
    let mut latency_by_unit: Vec<f64> = Vec::new();

    for uid in &arm_analysis_unit_ids {
        if let Some(pending_key) = scan.pending_order_by_unit.get(*uid) {
            let dominates = match dyn_state.first_observation_by_unit.get(*uid) {
                None => true,
                Some(first) => pending_key < &first.order_key,
            };
            if dominates {
                pending_analysis_exposures += 1;
            }
        }
        if let Some(obs) = dyn_state.first_observation_by_unit.get(*uid) {
            if let Some(c) = obs.cost_usd {
                fully_priced_unit_costs.push(c);
            }
            if let Some(q) = obs.quality {
                quality_by_unit.push(q);
            }
            if let Some(l) = obs.latency_ms {
                latency_by_unit.push(l);
            }
        }
    }

    let assigned_units = arm_analysis_unit_ids.len() as i64;
    let fully_priced_units_len = fully_priced_unit_costs.len() as i64;
    let unit_pricing_coverage_raw = if assigned_units > 0 {
        fully_priced_units_len as f64 / assigned_units as f64
    } else {
        0.0
    };

    let analysis_arm = json!({
        "assignedUnits": assigned_units,
        "fullyPricedCosts": fully_priced_unit_costs
            .iter()
            .map(|&v| f64_to_json(v))
            .collect::<Vec<_>>(),
        "pricingCoverage": f64_to_json(unit_pricing_coverage_raw),
        "qualityByUnit": quality_by_unit
            .iter()
            .map(|&v| f64_to_json(v))
            .collect::<Vec<_>>(),
        "latencyByUnit": latency_by_unit
            .iter()
            .map(|&v| f64_to_json(v))
            .collect::<Vec<_>>(),
    });

    let p90_latency: Option<i64> = if dyn_state.latencies.is_empty() {
        None
    } else {
        let mut sorted_lat = dyn_state.latencies.clone();
        sorted_lat.sort_unstable();
        let idx = ((0.9_f64 * sorted_lat.len() as f64).ceil() as isize - 1).max(0) as usize;
        Some(sorted_lat[idx.min(sorted_lat.len() - 1)])
    };

    let oracle_successes = dyn_state.oracle_passed;
    let oracle_cost_per_success = if oracle_successes > 0
        && dyn_state.oracle_evaluated > 0
        && dyn_state.oracle_actual_priced == dyn_state.oracle_evaluated
    {
        Some(py_round(
            dyn_state.oracle_actual_cost_usd / oracle_successes as f64,
            6,
        ))
    } else {
        None
    };
    let public_oracle_cost_per_success = if oracle_successes > 0
        && dyn_state.oracle_evaluated > 0
        && dyn_state.oracle_public_priced == dyn_state.oracle_evaluated
    {
        Some(py_round(
            dyn_state.oracle_public_price_cost_usd / oracle_successes as f64,
            6,
        ))
    } else {
        None
    };

    let analysis_cost_per_unit = if !fully_priced_unit_costs.is_empty() {
        let total: f64 = fully_priced_unit_costs.iter().sum();
        Some(py_round(total / fully_priced_unit_costs.len() as f64, 6))
    } else {
        None
    };
    let actual_cw_per_turn = if scan.actual_cache_write_cost_samples > 0 {
        Some(py_round(
            scan.total_actual_cache_write_cost_usd / scan.actual_cache_write_cost_samples as f64,
            6,
        ))
    } else {
        None
    };
    let public_cw_per_turn = if scan.public_cache_write_cost_samples > 0 {
        Some(py_round(
            scan.total_public_price_cache_write_cost_usd
                / scan.public_cache_write_cost_samples as f64,
            6,
        ))
    } else {
        None
    };
    let cost_per_priced_turn = if priced > 0 {
        Some(py_round(dyn_state.total_cost_usd / priced as f64, 6))
    } else {
        None
    };
    let cost_per_fully_priced_conv = if fully_priced_conv_count > 0 {
        Some(py_round(
            fully_priced_conv_cost / fully_priced_conv_count as f64,
            6,
        ))
    } else {
        None
    };
    let prompt_tokens_per_turn = if turns > 0 {
        Some(py_round(prompt as f64 / turns as f64, 1))
    } else {
        None
    };
    let rounds_per_turn = if turns > 0 {
        Some(py_round(scan.rounds as f64 / turns as f64, 2))
    } else {
        None
    };
    let latency_avg_ms: Option<i64> = if dyn_state.latency_samples > 0 {
        Some(
            (dyn_state.latency_ms as f64 / dyn_state.latency_samples as f64).round_ties_even()
                as i64,
        )
    } else {
        None
    };

    let mut pub_arm = Map::new();
    pub_arm.insert(
        "conversations".into(),
        Value::from(scan.conversation_ids.len() as i64),
    );
    pub_arm.insert("turns".into(), Value::from(turns));
    pub_arm.insert("pricedTurns".into(), Value::from(priced));
    pub_arm.insert(
        "unpricedTurns".into(),
        Value::from(dyn_state.unpriced_turns),
    );
    pub_arm.insert(
        "totalCostUsd".into(),
        f64_to_json(py_round(dyn_state.total_cost_usd, 6)),
    );
    pub_arm.insert(
        "totalCostCny".into(),
        f64_to_json(py_round(dyn_state.total_cost_cny, 6)),
    );
    pub_arm.insert(
        "publicPricedTurns".into(),
        Value::from(scan.public_priced_turns),
    );
    pub_arm.insert(
        "totalPublicPriceCostUsd".into(),
        f64_to_json(py_round(scan.total_public_price_cost_usd, 6)),
    );
    pub_arm.insert(
        "totalPublicPriceCostCny".into(),
        f64_to_json(py_round(scan.total_public_price_cost_cny, 6)),
    );
    pub_arm.insert(
        "totalActualCacheWriteCostUsd".into(),
        f64_to_json(py_round(scan.total_actual_cache_write_cost_usd, 6)),
    );
    pub_arm.insert(
        "totalPublicPriceCacheWriteCostUsd".into(),
        f64_to_json(py_round(scan.total_public_price_cache_write_cost_usd, 6)),
    );
    pub_arm.insert(
        "actualCacheWriteCostSamples".into(),
        Value::from(scan.actual_cache_write_cost_samples),
    );
    pub_arm.insert(
        "publicCacheWriteCostSamples".into(),
        Value::from(scan.public_cache_write_cost_samples),
    );
    pub_arm.insert("promptTokens".into(), Value::from(prompt));
    pub_arm.insert(
        "uncachedInputTokens".into(),
        Value::from(scan.uncached_input_tokens),
    );
    pub_arm.insert("outputTokens".into(), Value::from(scan.output_tokens));
    pub_arm.insert("reasoningTokens".into(), Value::from(scan.reasoning_tokens));
    pub_arm.insert(
        "cacheReadTokens".into(),
        Value::from(scan.cache_read_tokens),
    );
    pub_arm.insert(
        "cacheWriteTokens".into(),
        Value::from(scan.cache_write_tokens),
    );
    pub_arm.insert(
        "contextRoundSamples".into(),
        Value::from(scan.context_round_samples),
    );
    pub_arm.insert(
        "stablePrefixTokens".into(),
        Value::from(scan.stable_prefix_tokens),
    );
    pub_arm.insert(
        "toolSchemaTokens".into(),
        Value::from(scan.tool_schema_tokens),
    );
    pub_arm.insert(
        "rawToolResultTokens".into(),
        Value::from(scan.raw_tool_result_tokens),
    );
    pub_arm.insert(
        "modelToolResultTokens".into(),
        Value::from(scan.model_tool_result_tokens),
    );
    pub_arm.insert("rounds".into(), Value::from(scan.rounds));
    pub_arm.insert(
        "latencySamples".into(),
        Value::from(dyn_state.latency_samples),
    );
    pub_arm.insert(
        "oracleEvaluated".into(),
        Value::from(dyn_state.oracle_evaluated),
    );
    pub_arm.insert("oraclePassed".into(), Value::from(dyn_state.oracle_passed));
    pub_arm.insert(
        "oracleActualPriced".into(),
        Value::from(dyn_state.oracle_actual_priced),
    );
    pub_arm.insert(
        "oracleActualCostUsd".into(),
        f64_to_json(dyn_state.oracle_actual_cost_usd),
    );
    pub_arm.insert(
        "oraclePublicPriced".into(),
        Value::from(dyn_state.oracle_public_priced),
    );
    pub_arm.insert(
        "oraclePublicPriceCostUsd".into(),
        f64_to_json(dyn_state.oracle_public_price_cost_usd),
    );
    pub_arm.insert("compactions".into(), Value::from(scan.compactions));
    pub_arm.insert("mcpSearches".into(), Value::from(scan.mcp_searches));
    pub_arm.insert(
        "mcpSearchMisses".into(),
        Value::from(scan.mcp_search_misses),
    );
    pub_arm.insert(
        "prefixTransitions".into(),
        Value::from(scan.prefix_transitions),
    );
    pub_arm.insert("prefixMutations".into(), Value::from(scan.prefix_mutations));
    pub_arm.insert(
        "evidenceRetained".into(),
        Value::from(scan.evidence_retained),
    );
    pub_arm.insert("evidenceLost".into(), Value::from(scan.evidence_lost));
    pub_arm.insert(
        "toolExposureSamples".into(),
        Value::from(scan.tool_exposure_samples),
    );
    pub_arm.insert("availableTools".into(), Value::from(scan.available_tools));
    pub_arm.insert("exposedTools".into(), Value::from(scan.exposed_tools));
    pub_arm.insert("models".into(), map_counts_to_json(&scan.models));
    pub_arm.insert("providers".into(), map_counts_to_json(&scan.providers));
    pub_arm.insert(
        "pricingSources".into(),
        map_counts_to_json(&scan.pricing_sources),
    );
    pub_arm.insert(
        "assignedUnits".into(),
        Value::from(scan.assignment_units.len() as i64),
    );
    pub_arm.insert("analysisUnits".into(), Value::from(assigned_units));
    pub_arm.insert(
        "fullyPricedConversations".into(),
        Value::from(fully_priced_conv_count),
    );
    pub_arm.insert(
        "fullyPricedAssignmentUnits".into(),
        Value::from(fully_priced_units_len),
    );
    pub_arm.insert(
        "analysisCostPerFullyPricedAssignmentUnitUsd".into(),
        f64_opt_to_json(analysis_cost_per_unit),
    );
    pub_arm.insert(
        "assignmentUnitPricingCoverage".into(),
        f64_opt_to_json(rounded_ratio(
            fully_priced_units_len as f64,
            assigned_units as f64,
            4,
        )),
    );
    pub_arm.insert(
        "actualCacheWriteCostPerObservedTurnUsd".into(),
        f64_opt_to_json(actual_cw_per_turn),
    );
    pub_arm.insert(
        "publicCacheWriteCostPerObservedTurnUsd".into(),
        f64_opt_to_json(public_cw_per_turn),
    );
    pub_arm.insert(
        "costPerPricedTurnUsd".into(),
        f64_opt_to_json(cost_per_priced_turn),
    );
    pub_arm.insert(
        "costPerFullyPricedConversationUsd".into(),
        f64_opt_to_json(cost_per_fully_priced_conv),
    );
    pub_arm.insert(
        "pricingCoverage".into(),
        f64_opt_to_json(rounded_ratio(priced as f64, turns as f64, 4)),
    );
    pub_arm.insert(
        "publicPricingCoverage".into(),
        f64_opt_to_json(rounded_ratio(
            scan.public_priced_turns as f64,
            turns as f64,
            4,
        )),
    );
    pub_arm.insert(
        "promptTokensPerTurn".into(),
        f64_opt_to_json(prompt_tokens_per_turn),
    );
    pub_arm.insert("roundsPerTurn".into(), f64_opt_to_json(rounds_per_turn));
    pub_arm.insert(
        "cacheReadRatio".into(),
        f64_opt_to_json(rounded_ratio(
            scan.cache_read_tokens as f64,
            prompt as f64,
            4,
        )),
    );
    pub_arm.insert(
        "latencyAvgMs".into(),
        latency_avg_ms.map(Value::from).unwrap_or(Value::Null),
    );
    pub_arm.insert(
        "latencyP90Ms".into(),
        p90_latency.map(Value::from).unwrap_or(Value::Null),
    );
    pub_arm.insert(
        "terminalWithoutErrorRate".into(),
        f64_opt_to_json(rounded_ratio(
            dyn_state.terminal_without_error as f64,
            turns as f64,
            4,
        )),
    );
    pub_arm.insert(
        "oraclePassRate".into(),
        f64_opt_to_json(rounded_ratio(
            dyn_state.oracle_passed as f64,
            dyn_state.oracle_evaluated as f64,
            4,
        )),
    );
    pub_arm.insert(
        "costPerOracleSuccessUsd".into(),
        f64_opt_to_json(oracle_cost_per_success),
    );
    pub_arm.insert(
        "publicPriceCostPerOracleSuccessUsd".into(),
        f64_opt_to_json(public_oracle_cost_per_success),
    );
    pub_arm.insert(
        "stablePrefixTokensPerContextRound".into(),
        f64_opt_to_json(rounded_ratio(
            scan.stable_prefix_tokens as f64,
            scan.context_round_samples as f64,
            1,
        )),
    );
    pub_arm.insert(
        "toolSchemaTokensPerContextRound".into(),
        f64_opt_to_json(rounded_ratio(
            scan.tool_schema_tokens as f64,
            scan.context_round_samples as f64,
            1,
        )),
    );
    pub_arm.insert(
        "rawToolResultTokensPerContextRound".into(),
        f64_opt_to_json(rounded_ratio(
            scan.raw_tool_result_tokens as f64,
            scan.context_round_samples as f64,
            1,
        )),
    );
    pub_arm.insert(
        "modelToolResultTokensPerContextRound".into(),
        f64_opt_to_json(rounded_ratio(
            scan.model_tool_result_tokens as f64,
            scan.context_round_samples as f64,
            1,
        )),
    );
    pub_arm.insert(
        "mcpSearchMissRate".into(),
        f64_opt_to_json(rounded_ratio(
            scan.mcp_search_misses as f64,
            scan.mcp_searches as f64,
            4,
        )),
    );
    pub_arm.insert(
        "prefixMutationRate".into(),
        f64_opt_to_json(rounded_ratio(
            scan.prefix_mutations as f64,
            scan.prefix_transitions as f64,
            4,
        )),
    );
    pub_arm.insert(
        "evidenceRetentionRate".into(),
        f64_opt_to_json(rounded_ratio(
            scan.evidence_retained as f64,
            (scan.evidence_retained + scan.evidence_lost) as f64,
            4,
        )),
    );
    pub_arm.insert(
        "availableToolsAvg".into(),
        f64_opt_to_json(rounded_ratio(
            scan.available_tools as f64,
            scan.tool_exposure_samples as f64,
            1,
        )),
    );
    pub_arm.insert(
        "exposedToolsAvg".into(),
        f64_opt_to_json(rounded_ratio(
            scan.exposed_tools as f64,
            scan.tool_exposure_samples as f64,
            1,
        )),
    );
    pub_arm.insert(
        "compactionsPerTurn".into(),
        f64_opt_to_json(rounded_ratio(scan.compactions as f64, turns as f64, 4)),
    );

    (
        Value::Object(pub_arm),
        analysis_arm,
        pending_analysis_exposures,
    )
}

fn pct_delta(control: Option<f64>, optimized: Option<f64>) -> Option<f64> {
    match (control, optimized) {
        (Some(c), Some(o)) if c != 0.0 => Some(py_round((o - c) / c * 100.0, 2)),
        _ => None,
    }
}

pub(crate) fn op_build_analysis_input(payload: &Value) -> CoreUtilsResult<Value> {
    let state: ScanState = serde_json::from_value(
        payload
            .get("state")
            .cloned()
            .ok_or_else(|| bad_request("state is required", "state"))?,
    )
    .map_err(|e| bad_request(format!("invalid scan state: {e}"), "state"))?;

    let extracted_slice = payload
        .get("extracted")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let experiment_id = payload
        .get("experiment_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let min_sample_size = payload
        .get("min_sample_size")
        .and_then(Value::as_i64)
        .unwrap_or(20);
    let fixed_horizon = payload
        .get("fixed_horizon")
        .and_then(Value::as_i64)
        .unwrap_or(40);
    let spec_digest = payload
        .get("spec_digest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let analysis_closed = payload
        .get("analysis_closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let analysis_start_ms = payload
        .get("analysis_start_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let analysis_sealed_ms = payload
        .get("analysis_sealed_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let truncated = payload
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut control_dyn = ArmDynamicState::default();
    let mut optimized_dyn = ArmDynamicState::default();
    let mut metric_extraction_errors: i64 = 0;
    let empty_map = Map::new();

    for (idx, meta) in state.completed.iter().enumerate() {
        let ext_entry = extracted_slice.get(idx).and_then(Value::as_object);
        let extraction_failed = !ext_entry
            .and_then(|e| e.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if extraction_failed {
            metric_extraction_errors += 1;
        }
        let ext_values = ext_entry
            .and_then(|e| e.get("values"))
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);

        let mut cost_usd = safe_number(ext_values.get("tofu.context-cost/cost.usd"));
        if cost_usd.is_none() && extraction_failed {
            cost_usd = meta.fallback_cost_usd;
        }
        let oracle_passed: Option<bool> = if extraction_failed {
            meta.fallback_oracle_passed
        } else {
            ext_values
                .get("tofu.context-cost/quality.oracle_passed")
                .and_then(Value::as_bool)
        };
        let (latency_value, latency_int): (Option<f64>, i64) = if extraction_failed {
            let lv = meta.fallback_latency_ms;
            let li = lv
                .filter(|v| v.is_finite())
                .map(|v| (v.trunc() as i64).max(0))
                .unwrap_or(0);
            (lv, li)
        } else {
            let raw_lat = ext_values.get("tofu.context-cost/latency.ms");
            (safe_number(raw_lat), safe_int(raw_lat))
        };
        let terminal_without_error = if extraction_failed {
            meta.fallback_terminal_without_error == Some(true)
        } else {
            ext_values.get("tofu.context-cost/health.terminal_without_error")
                == Some(&Value::Bool(true))
        };

        let dyn_arm = if meta.arm == "control" {
            &mut control_dyn
        } else {
            &mut optimized_dyn
        };

        let obs = FirstObs {
            order_key: meta.order_key.clone(),
            cost_usd,
            quality: oracle_passed.map(|b| if b { 1.0 } else { 0.0 }),
            latency_ms: latency_value,
        };
        match dyn_arm.first_observation_by_unit.get(&meta.unit_id) {
            Some(existing) if existing.order_key <= obs.order_key => {}
            _ => {
                dyn_arm
                    .first_observation_by_unit
                    .insert(meta.unit_id.clone(), obs);
            }
        }

        let conv_cost = dyn_arm
            .conversation_costs
            .entry(meta.conv_id.clone())
            .or_default();
        conv_cost.turns += 1;
        if let Some(cu) = cost_usd {
            dyn_arm.priced_turns += 1;
            dyn_arm.total_cost_usd += cu;
            conv_cost.priced_turns += 1;
            conv_cost.cost_usd += cu;
            if let Some(cc) = meta.cost_cny {
                dyn_arm.total_cost_cny += cc;
            }
        } else {
            dyn_arm.unpriced_turns += 1;
        }

        dyn_arm.latency_ms += latency_int;
        if latency_value.is_some() {
            dyn_arm.latency_samples += 1;
            dyn_arm.latencies.push(latency_int);
        }
        if terminal_without_error {
            dyn_arm.terminal_without_error += 1;
        }
        if let Some(passed) = oracle_passed {
            dyn_arm.oracle_evaluated += 1;
            if passed {
                dyn_arm.oracle_passed += 1;
            }
            if let Some(cu) = cost_usd {
                dyn_arm.oracle_actual_priced += 1;
                dyn_arm.oracle_actual_cost_usd += cu;
            }
            if let Some(pcu) = meta.public_cost_usd {
                dyn_arm.oracle_public_priced += 1;
                dyn_arm.oracle_public_price_cost_usd += pcu;
            }
        }
    }

    let mut ordered_units: Vec<String> = state.unit_arms.keys().cloned().collect();
    ordered_units.sort_by(|a, b| {
        let key_a = state
            .unit_exposure_order
            .get(a)
            .cloned()
            .unwrap_or_else(|| OrderKey(i64::MAX, i64::MAX, String::new(), a.clone()));
        let key_b = state
            .unit_exposure_order
            .get(b)
            .cloned()
            .unwrap_or_else(|| OrderKey(i64::MAX, i64::MAX, String::new(), b.clone()));
        key_a.cmp(&key_b)
    });

    let fixed_horizon_reached = (ordered_units.len() as i64) >= fixed_horizon;
    let analysis_unit_ids: BTreeSet<String> = ordered_units
        .iter()
        .take(fixed_horizon.max(0) as usize)
        .cloned()
        .collect();

    let (control_public, control_analysis, control_pending) =
        build_arm_outputs(&state.control, &control_dyn, &analysis_unit_ids);
    let (optimized_public, optimized_analysis, optimized_pending) =
        build_arm_outputs(&state.optimized, &optimized_dyn, &analysis_unit_ids);
    let pending_analysis_exposures = control_pending + optimized_pending;

    let arm_f64 = |arm: &Value, key: &str| arm.get(key).and_then(Value::as_f64);

    let turn_delta = pct_delta(
        arm_f64(&control_public, "costPerPricedTurnUsd"),
        arm_f64(&optimized_public, "costPerPricedTurnUsd"),
    );
    let all_observed_conversation_delta = pct_delta(
        arm_f64(&control_public, "costPerFullyPricedConversationUsd"),
        arm_f64(&optimized_public, "costPerFullyPricedConversationUsd"),
    );
    let conversation_delta = pct_delta(
        arm_f64(
            &control_public,
            "analysisCostPerFullyPricedAssignmentUnitUsd",
        ),
        arm_f64(
            &optimized_public,
            "analysisCostPerFullyPricedAssignmentUnitUsd",
        ),
    );
    let quality_delta = match (
        arm_f64(&control_public, "oraclePassRate"),
        arm_f64(&optimized_public, "oraclePassRate"),
    ) {
        (Some(c), Some(o)) => Some(py_round(o - c, 4)),
        _ => None,
    };
    let success_cost_delta = pct_delta(
        arm_f64(&control_public, "publicPriceCostPerOracleSuccessUsd"),
        arm_f64(&optimized_public, "publicPriceCostPerOracleSuccessUsd"),
    );
    let cache_write_cost_delta = pct_delta(
        arm_f64(&control_public, "publicCacheWriteCostPerObservedTurnUsd"),
        arm_f64(&optimized_public, "publicCacheWriteCostPerObservedTurnUsd"),
    );

    let analysis_sealed_opt = if analysis_sealed_ms > 0 {
        Value::from(analysis_sealed_ms)
    } else {
        Value::Null
    };
    let analysis_started_opt = if analysis_start_ms > 0 {
        Value::from(analysis_start_ms)
    } else {
        Value::Null
    };

    let observed_digests: Vec<Value> = state
        .observed_spec_digests
        .iter()
        .cloned()
        .map(Value::String)
        .collect();

    let analysis_payload = json!({
        "arms": {
            "control": control_analysis,
            "optimized": optimized_analysis,
        },
        "analysisClosed": analysis_closed,
        "analysisStartVerified": analysis_start_ms > 0,
        "analysisSealVerified": analysis_closed && analysis_sealed_ms > 0,
        "analysisSealedAt": &analysis_sealed_opt,
        "fixedHorizonReached": fixed_horizon_reached,
        "observedAssignmentUnits": ordered_units.len() as i64,
        "analyzedAssignmentUnits": analysis_unit_ids.len() as i64,
        "truncated": truncated,
        "invalidRows": state.invalid_rows,
        "observedSpecDigests": observed_digests,
        "unversionedOutcomes": state.unversioned_outcomes,
        "unverifiedExposures": state.unverified_exposures,
        "pendingExposures": pending_analysis_exposures,
        "crossArmUnits": state.cross_arm_units.len() as i64,
        "metricExtractionErrors": metric_extraction_errors,
    });

    let point_estimate_cheaper = conversation_delta.is_some_and(|d| d < 0.0);

    let report_shell = json!({
        "contractVersion": "tofu.experiment-report/v1",
        "experiment_id": &experiment_id,
        "experimentId": &experiment_id,
        "specDigest": spec_digest,
        "windowDays": state.days,
        "assignmentUnit": "conversation",
        "minSampleSize": min_sample_size,
        "maximumAssignmentUnits": fixed_horizon,
        "observedAssignmentUnits": ordered_units.len() as i64,
        "analyzedAssignmentUnits": analysis_unit_ids.len() as i64,
        "analysisClosed": analysis_closed,
        "analysisStartVerified": analysis_start_ms > 0,
        "analysisSealVerified": analysis_closed && analysis_sealed_ms > 0,
        "analysisStartedAt": analysis_started_opt,
        "analysisSealedAt": analysis_sealed_opt,
        "fixedHorizonReached": fixed_horizon_reached,
        "invalidRows": state.invalid_rows,
        "truncated": truncated,
        "funnel": {
            "outcomesByStatus": map_counts_to_json(&state.funnel_statuses),
            "unversionedOutcomes": state.unversioned_outcomes,
            "unverifiedExposures": state.unverified_exposures,
            "pendingExposures": state.pending_exposure_units.len() as i64,
            "pendingAnalysisExposures": pending_analysis_exposures,
            "lifecycleWindowViolations": state.lifecycle_window_violations,
            "crossArmUnits": state.cross_arm_units.len() as i64,
            "metricExtractionErrors": metric_extraction_errors,
        },
        "arms": {
            "control": control_public,
            "optimized": optimized_public,
        },
        "comparison": {
            "costPerConversationDeltaPct": f64_opt_to_json(conversation_delta),
            "allObservedCostPerConversationDeltaPct": f64_opt_to_json(all_observed_conversation_delta),
            "costPerPricedTurnDeltaPct": f64_opt_to_json(turn_delta),
            "oraclePassRateDelta": f64_opt_to_json(quality_delta),
            "publicPriceCostPerOracleSuccessDeltaPct": f64_opt_to_json(success_cost_delta),
            "publicCacheWriteCostPerTurnDeltaPct": f64_opt_to_json(cache_write_cost_delta),
            "pointEstimateOptimizedCheaper": point_estimate_cheaper,
            "optimizedIsCheaper": false,
        },
    });

    Ok(json!({
        "analysis_payload": analysis_payload,
        "report_shell": report_shell,
        "fixed_horizon_reached": fixed_horizon_reached,
    }))
}

pub(crate) fn op_finalize_report(payload: &Value) -> CoreUtilsResult<Value> {
    let mut report = payload
        .get("report_shell")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| bad_request("report_shell is required", "report_shell"))?;
    let analysis_error = payload
        .get("analysis_error")
        .and_then(Value::as_str)
        .unwrap_or("");
    let analysis_closed = payload
        .get("analysis_closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let analysis_start_ms = payload
        .get("analysis_start_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let analysis_sealed_ms = payload
        .get("analysis_sealed_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let fixed_horizon_reached = payload
        .get("fixed_horizon_reached")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fixed_horizon = payload
        .get("fixed_horizon")
        .and_then(Value::as_i64)
        .unwrap_or(40);

    let decision: Value = if !analysis_error.is_empty() {
        json!({
            "contractVersion": "tofu.experiment-decision/v1",
            "status": "invalid_data",
            "dataValid": false,
            "sampleReady": false,
            "pricingReady": false,
            "qualityReady": false,
            "latencyReady": false,
            "srmReady": false,
            "analysisClosed": analysis_closed,
            "analysisStartVerified": analysis_start_ms > 0,
            "analysisSealVerified": analysis_closed && analysis_sealed_ms > 0,
            "fixedHorizonReached": fixed_horizon_reached,
            "maximumAssignmentUnits": fixed_horizon,
            "decisionEligible": false,
            "promotionEligible": false,
            "blockers": ["analyzer_unavailable"],
            "analysisError": analysis_error,
        })
    } else {
        payload
            .get("decision")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()))
    };

    let dec_bool = |key: &str| decision.get(key).is_some_and(py_truthy);
    let promo_eligible = dec_bool("promotionEligible");

    report.insert("ready".into(), Value::Bool(dec_bool("decisionEligible")));
    report.insert("sampleReady".into(), Value::Bool(dec_bool("sampleReady")));
    report.insert("pricingReady".into(), Value::Bool(dec_bool("pricingReady")));
    report.insert("qualityReady".into(), Value::Bool(dec_bool("qualityReady")));
    report.insert("latencyReady".into(), Value::Bool(dec_bool("latencyReady")));
    report.insert("promotionEligible".into(), Value::Bool(promo_eligible));
    report.insert("decision".into(), decision);

    if let Some(comp) = report.get_mut("comparison").and_then(Value::as_object_mut) {
        comp.insert("optimizedIsCheaper".into(), Value::Bool(promo_eligible));
    }
    report.insert("methodology".into(), Value::String(METHODOLOGY.into()));

    Ok(Value::Object(report))
}
