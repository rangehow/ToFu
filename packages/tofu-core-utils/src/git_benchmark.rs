//! Pure-Rust domain engine for Cluster D:
//!   - `packages/tofu-core-utils/src` (v1/v2 contract validation, Wilson score intervals, acceptance decisions, pricing)
//!   - `packages/tofu-core-utils/src` (checkpoint path policy, semantic gates, publication ref parsing)
//!   - `packages/tofu-project/src/git_landing_engine.rs` (Git output parsers, diffstat, porcelain, worktree inventory, status payload)
//!   - `packages/tofu-project/src/git_landing_engine.rs` (source-ref validation, diff-tree/index parsers, publication planner)

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::cost_engine::{
    normalize_usage_custom, py_round, split_input_tokens, validate_reported_usage_counters,
};
use crate::error::{CoreError, CoreResult};
use crate::pycompat::{py_str, py_strip, py_truthy, strict_int};
use crate::telemetry_traj::prompt_profile_evidence_matches;

// ============================================================================
// 1. packages/tofu-core-utils/src
// ============================================================================

pub const BENCH_CONTRACT_V1: &str = "tofu-benchmark/v1";
pub const BENCH_CONTRACT_V2: &str = "tofu-benchmark/v2";
pub const BENCH_RELEASE_POLICY: &str = "tofu-long-agent-quality-first/v1";
pub const BENCH_DEFAULT_HARD_BUDGET_USD: f64 = 1500.0;
pub const BENCH_DEFAULT_PAUSE_BUDGET_USD: f64 = 1200.0;

const BENCH_RECORD_TYPES: &[&str] = &["manifest", "task", "attempt", "summary"];

fn bench_err(msg: impl Into<String>) -> CoreError {
    CoreError::new("BenchmarkContractError", msg)
}

pub fn kimi_k3_price_card() -> Value {
    json!({
        "currency": "USD",
        "inputUsdPerMillion": 2.76,
        "outputUsdPerMillion": 13.81,
        "cacheReadUsdPerMillion": 0.276,
        "cacheReadMultiplier": 0.10,
        "snapshot": "kimi-k3-2026-08-24",
    })
}

fn release_task_matrix_v2() -> BTreeMap<(String, String), i64> {
    let mut m = BTreeMap::new();
    m.insert(
        ("software_engineering".into(), "swe-bench-verified".into()),
        500,
    );
    m.insert(
        ("software_engineering".into(), "terminal-bench-2.1".into()),
        89 * 5,
    );
    m.insert(
        (
            "integrated_multi_tool".into(),
            "frozen-integrated-tools".into(),
        ),
        200,
    );
    m.insert(("long_continuity".into(), "frozen-continuity".into()), 200);
    m.insert(
        ("frozen_research".into(), "frozen-source-packs".into()),
        200,
    );
    m.insert(("long_writing".into(), "frozen-writing".into()), 200);
    m.insert(
        ("fault_recovery".into(), "frozen-fault-recovery".into()),
        100,
    );
    m
}

fn prompt_profile_arm_expectation(arm: &str) -> Option<&'static str> {
    match arm {
        "prompt_lean_kimi" | "combined_v2" => Some("lean"),
        "prompt_ablate_url" => Some("lean_no_url"),
        "prompt_ablate_safety" => Some("lean_no_safety"),
        "prompt_ablate_tools" => Some("lean_no_tools"),
        "prompt_ablate_output" => Some("lean_no_output"),
        "prompt_ablate_autonomy" => Some("lean_no_autonomy"),
        _ => None,
    }
}

fn is_sha256_hex(v: Option<&Value>) -> bool {
    let Some(val) = v else {
        return false;
    };
    if val.is_null() {
        return false;
    }
    let s = py_str(val).to_lowercase();
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn req_nonblank_str(obj: &Map<String, Value>, field: &str, err_msg: &str) -> CoreResult<String> {
    let raw = obj
        .get(field)
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if py_strip(&raw).is_empty() {
        return Err(bench_err(err_msg));
    }
    Ok(raw)
}

fn req_mapping<'a>(obj: &'a Map<String, Value>, field: &str) -> CoreResult<&'a Map<String, Value>> {
    obj.get(field)
        .and_then(Value::as_object)
        .ok_or_else(|| bench_err(format!("{field} must be an object")))
}

fn coerce_f64_strict(v: Option<&Value>, err_msg: &str) -> CoreResult<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().ok_or_else(|| bench_err(err_msg)),
        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| bench_err(err_msg)),
        _ => Err(bench_err(err_msg)),
    }
}

fn coerce_f64_or_zero(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub fn bench_validate_release_task_matrix_v2(task_table: &Value) -> CoreResult<Value> {
    let Some(arr) = task_table.as_array() else {
        return Err(bench_err("release task rows must be objects"));
    };
    let mut counts: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut task_ids: HashSet<String> = HashSet::new();
    for row in arr {
        let Some(m) = row.as_object() else {
            return Err(bench_err("release task rows must be objects"));
        };
        let task_id = m
            .get("taskId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let family = m
            .get("family")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let dataset = m
            .get("dataset")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if task_id.is_empty() || family.is_empty() || dataset.is_empty() {
            return Err(bench_err(
                "release tasks require taskId, family, and dataset",
            ));
        }
        if !task_ids.insert(task_id.clone()) {
            return Err(bench_err(format!("duplicate release taskId: {task_id}")));
        }
        *counts.entry((family, dataset)).or_insert(0) += 1;
    }
    if counts != release_task_matrix_v2() {
        return Err(bench_err(format!(
            "release task matrix mismatch: observed={counts:?}"
        )));
    }
    let mut shape = Map::new();
    for ((family, dataset), count) in counts {
        shape.insert(format!("{family}/{dataset}"), Value::from(count));
    }
    Ok(json!({
        "contractVersion": BENCH_CONTRACT_V2,
        "tasks": task_ids.len(),
        "shape": Value::Object(shape),
    }))
}

fn validate_manifest_v2(record: &Map<String, Value>) -> CoreResult<()> {
    for field in [
        "harness",
        "agent",
        "datasetSnapshot",
        "priceCard",
        "sandbox",
        "retryRule",
        "toolPermissions",
        "artifactLimits",
    ] {
        req_mapping(record, field)?;
    }
    for field in [
        "providerFace",
        "providerSlotId",
        "thinking",
        "experimentArm",
        "promptDigest",
        "toolSchemaDigest",
    ] {
        req_nonblank_str(record, field, &format!("manifest.{field} is required"))?;
    }
    for field in ["promptDigest", "toolSchemaDigest"] {
        if !is_sha256_hex(record.get(field)) {
            return Err(bench_err(format!(
                "manifest.{field} must be a SHA-256 digest"
            )));
        }
    }
    if record.get("model").and_then(Value::as_str) != Some("kimi-k3") {
        return Err(bench_err("v2 comparison model must be kimi-k3"));
    }
    let tasks = record
        .get("tasks")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| bench_err("manifest.tasks must be a non-empty list"))?;
    if tasks.iter().any(|r| !r.is_object()) {
        return Err(bench_err("every manifest task must be an object"));
    }
    let mut task_ids: Vec<String> = Vec::with_capacity(tasks.len());
    let mut seen_ids: HashSet<String> = HashSet::with_capacity(tasks.len());
    for row in tasks {
        let m = row.as_object().unwrap();
        let fam = m
            .get("family")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let ds = m
            .get("dataset")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if fam.is_empty() || ds.is_empty() {
            return Err(bench_err("every manifest task requires family and dataset"));
        }
        let tid = m
            .get("taskId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if tid.is_empty() {
            return Err(bench_err("every manifest task requires taskId"));
        }
        if !seen_ids.insert(tid.clone()) {
            return Err(bench_err("manifest taskIds must be unique"));
        }
        task_ids.push(tid);
    }
    let listed_ids: Vec<String> = record
        .get("taskIds")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    if task_ids != listed_ids {
        return Err(bench_err("manifest taskIds must match tasks in order"));
    }

    let harness = record["harness"].as_object().unwrap();
    let agent = record["agent"].as_object().unwrap();
    if harness.get("name").filter(|v| py_truthy(v)).is_none()
        || harness.get("version").filter(|v| py_truthy(v)).is_none()
    {
        return Err(bench_err("v2 harness requires name and version"));
    }
    if !(is_sha256_hex(harness.get("binarySha256")) || is_sha256_hex(harness.get("commitSha256"))) {
        return Err(bench_err("v2 harness requires a SHA-256 identity"));
    }
    if agent.get("name").filter(|v| py_truthy(v)).is_none()
        || agent.get("version").filter(|v| py_truthy(v)).is_none()
    {
        return Err(bench_err("v2 agent requires name and version"));
    }
    if !(is_sha256_hex(agent.get("binarySha256")) || is_sha256_hex(agent.get("commitSha256"))) {
        return Err(bench_err("v2 agent requires a SHA-256 identity"));
    }

    let dataset = record["datasetSnapshot"].as_object().unwrap();
    if dataset.get("id").filter(|v| py_truthy(v)).is_none() || !is_sha256_hex(dataset.get("sha256"))
    {
        return Err(bench_err("datasetSnapshot requires id and sha256"));
    }
    if dataset.get("diagnosticOnly") != Some(&Value::Bool(true))
        && dataset.get("frozen") != Some(&Value::Bool(true))
    {
        return Err(bench_err("release datasetSnapshot must be frozen"));
    }

    let pair_id = record
        .get("pairId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let comparison_role = record
        .get("comparisonRole")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if pair_id.is_empty() != comparison_role.is_empty() {
        return Err(bench_err(
            "v2 pairId and comparisonRole must be supplied together",
        ));
    }
    if !comparison_role.is_empty()
        && comparison_role != "baseline"
        && comparison_role != "candidate"
    {
        return Err(bench_err("v2 comparisonRole must be baseline or candidate"));
    }
    let is_release_matrix = dataset.get("releaseMatrix") == Some(&Value::Bool(true));
    if is_release_matrix && pair_id.is_empty() {
        return Err(bench_err(
            "release matrix manifests require pairId and comparisonRole",
        ));
    }
    if is_release_matrix
        && comparison_role == "baseline"
        && (agent.get("name").and_then(Value::as_str) != Some("codex")
            || agent.get("version").and_then(Value::as_str) != Some("0.149.1"))
    {
        return Err(bench_err("release baseline must identify Codex 0.149.1"));
    }
    if record.get("priceCard") != Some(&kimi_k3_price_card()) {
        return Err(bench_err(
            "v2 comparison requires the frozen Kimi price card",
        ));
    }

    let art_lim = record["artifactLimits"].as_object().unwrap();
    let mut art_vals = Vec::with_capacity(3);
    for field in [
        "maximumArtifactBytes",
        "maximumTaskArtifactBytes",
        "maximumRunArtifactBytes",
    ] {
        let Some(v) = art_lim.get(field).and_then(strict_int) else {
            return Err(bench_err(format!(
                "artifactLimits.{field} must be a positive integer"
            )));
        };
        if v <= 0 {
            return Err(bench_err(format!(
                "artifactLimits.{field} must be a positive integer"
            )));
        }
        art_vals.push(v);
    }
    if !(art_vals[0] <= art_vals[1] && art_vals[1] <= art_vals[2]) {
        return Err(bench_err(
            "artifact limits must satisfy artifact <= task <= run",
        ));
    }

    let retry = record["retryRule"].as_object().unwrap();
    let raw_max = retry.get("maxInfrastructureRetries");
    let max_r = match raw_max {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.as_i64(),
        Some(Value::Bool(_)) => {
            return Err(bench_err(
                "only preregistered infrastructure retries are allowed",
            ));
        }
        _ => {
            return Err(bench_err(
                "retryRule.maxInfrastructureRetries must be an integer",
            ));
        }
    };
    let retryable_ok = retry.get("retryableFailureClasses") == Some(&json!(["infrastructure"]));
    if max_r.is_none_or(|v| v < 0) || !retryable_ok {
        return Err(bench_err(
            "only preregistered infrastructure retries are allowed",
        ));
    }

    if is_release_matrix {
        bench_validate_release_task_matrix_v2(&Value::Array(tasks.clone()))?;
    }

    let controls = req_mapping(record, "comparisonControls")?;
    let required_controls = [
        ("codexVersion", json!("0.149.1")),
        ("codexEphemeral", json!(true)),
        ("codexIgnoreUserConfig", json!(true)),
        ("remoteCompactionV2", json!(false)),
        ("compactEndpointRequestsInvalidateTrial", json!(true)),
        ("proxyAdditionalModelCalls", json!(0)),
        ("formalLatencyUsesCodexFavoredCorrectedValue", json!(true)),
    ];
    for (k, expected) in required_controls {
        if controls.get(k) != Some(&expected) {
            return Err(bench_err(
                "v2 comparison controls do not match the frozen Codex contract",
            ));
        }
    }

    let limits = record["limits"].as_object().unwrap();
    if limits.get("costBudgetUsd").is_some_and(|v| !v.is_null()) {
        return Err(bench_err("v2 evaluation cost budget must be unlimited"));
    }
    if limits.get("costBudgetPolicy").and_then(Value::as_str)
        != Some("unlimited_preregistered_shape")
    {
        return Err(bench_err("v2 cost policy must freeze trial shape"));
    }
    let Some(timeout) = limits.get("timeoutSeconds").and_then(strict_int) else {
        return Err(bench_err("v2 timeoutSeconds must be a positive integer"));
    };
    if timeout <= 0 {
        return Err(bench_err("v2 timeoutSeconds must be a positive integer"));
    }
    let failure_rate = match limits.get("maximumInfrastructureFailureRate") {
        None => -1.0,
        Some(v) => coerce_f64_strict(Some(v), "maximumInfrastructureFailureRate must be a number")?,
    };
    if !failure_rate.is_finite() {
        return Err(bench_err("maximumInfrastructureFailureRate must be finite"));
    }
    if !(0.0..=1.0).contains(&failure_rate) {
        return Err(bench_err(
            "maximumInfrastructureFailureRate must be between 0 and 1",
        ));
    }
    Ok(())
}

fn validate_task_v2(record: &Map<String, Value>) -> CoreResult<()> {
    if record
        .get("family")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
        .is_empty()
    {
        return Err(bench_err("task.family is required"));
    }
    let Some(completed_at) = record.get("completedAt").and_then(strict_int) else {
        return Err(bench_err(
            "task.completedAt must be a non-negative integer timestamp",
        ));
    };
    if completed_at < 0 {
        return Err(bench_err(
            "task.completedAt must be a non-negative integer timestamp",
        ));
    }
    const LIST_FIELDS: &[&str] = &[
        "rounds",
        "contextBlocks",
        "toolSchemas",
        "toolResults",
        "compactions",
        "callGraph",
        "retries",
        "incidents",
        "judges",
        "orchestrationDecisions",
        "artifacts",
    ];
    for field in LIST_FIELDS {
        if !record.get(*field).is_some_and(Value::is_array) {
            return Err(bench_err(format!("task.{field} must be a list")));
        }
    }
    let agent = req_mapping(record, "agent")?;
    if agent.get("name").filter(|v| py_truthy(v)).is_none()
        || agent.get("version").filter(|v| py_truthy(v)).is_none()
    {
        return Err(bench_err("v2 task agent requires name and version"));
    }
    if !(is_sha256_hex(agent.get("binarySha256")) || is_sha256_hex(agent.get("commitSha256"))) {
        return Err(bench_err("v2 task agent requires a SHA-256 identity"));
    }
    if record
        .get("providerFace")
        .filter(|v| py_truthy(v))
        .is_none()
        || record
            .get("providerSlotId")
            .filter(|v| py_truthy(v))
            .is_none()
        || record.get("thinking").filter(|v| py_truthy(v)).is_none()
    {
        return Err(bench_err(
            "v2 task providerFace, providerSlotId, and thinking are required",
        ));
    }

    // Validate prompt profile adoption if arm is a prompt experiment arm.
    let arm = record
        .get("experimentArm")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if let Some(expected_profile) = prompt_profile_arm_expectation(&arm) {
        let mut evidence_rows: Vec<&Value> = Vec::new();
        if let Some(rounds) = record.get("rounds").and_then(Value::as_array) {
            for r in rounds {
                if let Some(pp) = r.get("promptProfile").filter(|v| v.is_object()) {
                    evidence_rows.push(pp);
                }
            }
        }
        if let Some(blocks) = record.get("contextBlocks").and_then(Value::as_array) {
            for b in blocks {
                if let Some(pp) = b
                    .get("provenance")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("promptProfile"))
                    .filter(|v| v.is_object())
                {
                    evidence_rows.push(pp);
                }
            }
        }
        if evidence_rows.is_empty()
            || !evidence_rows
                .iter()
                .all(|ev| prompt_profile_evidence_matches(ev, expected_profile, "kimi-k3"))
        {
            return Err(bench_err(format!(
                "v2 task arm {arm} requires applied prompt profile {expected_profile}"
            )));
        }
    }

    let cost = req_mapping(record, "cost")?;
    for field in LIST_FIELDS {
        if record[*field]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| !row.is_object())
        {
            return Err(bench_err("v2 task evidence rows must be objects"));
        }
    }
    let oracle = record["oracle"].as_object().unwrap();
    if oracle.get("type").filter(|v| py_truthy(v)).is_none() {
        return Err(bench_err("task.oracle.type is required"));
    }
    if cost.get("agentCostIncludesFailedAndCompactionCalls") != Some(&Value::Bool(true))
        || cost.get("simulatorAndJudgeExcluded") != Some(&Value::Bool(true))
    {
        return Err(bench_err("v2 task cost accounting flags are required"));
    }
    let agent_cost =
        coerce_f64_strict(cost.get("agentCostUsd"), "v2 task agentCostUsd is required")?;
    if !agent_cost.is_finite() || agent_cost < 0.0 {
        return Err(bench_err(
            "v2 task agentCostUsd must be finite and non-negative",
        ));
    }

    let latency = req_mapping(record, "latency")?;
    for field in [
        "rawWallMs",
        "oracleReadyMs",
        "queueMs",
        "ttftMs",
        "modelMs",
        "toolMs",
        "translationCpuMs",
        "proxyCpuMs",
        "codexFavoredCorrectedWallMs",
    ] {
        let value = match latency.get(field) {
            None => -1.0,
            Some(v) => coerce_f64_strict(Some(v), &format!("task.latency.{field} is invalid"))
                .unwrap_or(-1.0),
        };
        if !value.is_finite() || value < 0.0 {
            return Err(bench_err(format!("task.latency.{field} is invalid")));
        }
    }
    let raw_wall = coerce_f64_or_zero(latency.get("rawWallMs"));
    let oracle_ready = coerce_f64_or_zero(latency.get("oracleReadyMs"));
    if (raw_wall - oracle_ready).abs() > 1.0 {
        return Err(bench_err(
            "task.latency.rawWallMs must measure task start to oracle-ready",
        ));
    }
    let translation_cpu = coerce_f64_or_zero(latency.get("translationCpuMs"));
    let proxy_cpu = coerce_f64_or_zero(latency.get("proxyCpuMs"));
    if translation_cpu > proxy_cpu + 1e-9 {
        return Err(bench_err(
            "task.latency.translationCpuMs cannot exceed proxyCpuMs",
        ));
    }
    let corrected = coerce_f64_or_zero(latency.get("codexFavoredCorrectedWallMs"));
    let expected_corrected = (raw_wall - translation_cpu).max(0.0);
    if (corrected - expected_corrected).abs() > 1.0 {
        return Err(bench_err(
            "codexFavoredCorrectedWallMs must subtract translationCpuMs",
        ));
    }
    if record.get("model").and_then(Value::as_str) != Some("kimi-k3") {
        return Err(bench_err("v2 comparison model must be kimi-k3"));
    }
    Ok(())
}

pub fn bench_validate_record(record: &Value) -> CoreResult<()> {
    let Some(m) = record.as_object() else {
        return Err(bench_err("record must be a JSON object"));
    };
    let version = m
        .get("contractVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    if version != BENCH_CONTRACT_V1 && version != BENCH_CONTRACT_V2 {
        return Err(bench_err(
            "contractVersion must be tofu-benchmark/v1 or tofu-benchmark/v2",
        ));
    }
    let kind = m.get("recordType").and_then(Value::as_str).unwrap_or("");
    if !BENCH_RECORD_TYPES.contains(&kind) {
        return Err(bench_err(
            "recordType must be one of: attempt, manifest, summary, task",
        ));
    }
    req_nonblank_str(m, "runId", "runId is required")?;
    if kind == "manifest" {
        if !m.get("taskIds").is_some_and(Value::is_array) {
            return Err(bench_err("manifest.taskIds must be a list"));
        }
        let limits = m
            .get("limits")
            .and_then(Value::as_object)
            .ok_or_else(|| bench_err("manifest.limits must be an object"))?;
        if version == BENCH_CONTRACT_V1 {
            let hard = coerce_f64_or_zero(limits.get("hardBudgetUsd"));
            let pause = coerce_f64_or_zero(limits.get("pauseBudgetUsd"));
            if hard <= 0.0 || pause <= 0.0 || pause >= hard {
                return Err(bench_err(
                    "budget limits require 0 < pauseBudgetUsd < hardBudgetUsd",
                ));
            }
        } else {
            validate_manifest_v2(m)?;
        }
    } else if kind == "task" {
        for field in ["dataset", "taskId", "model", "experimentArm"] {
            req_nonblank_str(m, field, &format!("task.{field} is required"))?;
        }
        let oracle = m
            .get("oracle")
            .and_then(Value::as_object)
            .ok_or_else(|| bench_err("task.oracle.passed must be true, false, or null"))?;
        match oracle.get("passed") {
            Some(Value::Bool(_)) | Some(Value::Null) | None => {}
            _ => {
                return Err(bench_err("task.oracle.passed must be true, false, or null"));
            }
        }
        if !m.get("roundUsage").is_some_and(Value::is_array) {
            return Err(bench_err("task.roundUsage must be a list"));
        }
        if version == BENCH_CONTRACT_V2 {
            validate_task_v2(m)?;
        }
    }
    Ok(())
}

pub fn bench_canonical_usage(usage: &Value, usage_format: &str) -> CoreResult<Map<String, Value>> {
    let effective: Value = if usage_format == "responses" {
        let Some(m) = usage.as_object() else {
            return Err(bench_err("missing provider usage for Responses call"));
        };
        if !m.contains_key("input_tokens") || !m.contains_key("output_tokens") {
            return Err(bench_err("missing provider usage for Responses call"));
        }
        let mut details: HashMap<&str, Value> = HashMap::new();
        for parent in ["input_tokens_details", "output_tokens_details"] {
            match m.get(parent) {
                None | Some(Value::Null) => {
                    details.insert(parent, json!({}));
                }
                Some(v @ Value::Object(_)) => {
                    details.insert(parent, v.clone());
                }
                Some(_) => {
                    return Err(bench_err(format!(
                        "provider usage.{parent} must be an object"
                    )));
                }
            }
        }
        let mut mapped = Map::new();
        mapped.insert("prompt_tokens".into(), m["input_tokens"].clone());
        mapped.insert("completion_tokens".into(), m["output_tokens"].clone());
        mapped.insert(
            "prompt_tokens_details".into(),
            details.remove("input_tokens_details").unwrap(),
        );
        mapped.insert(
            "completion_tokens_details".into(),
            details.remove("output_tokens_details").unwrap(),
        );
        if let Some(tt) = m.get("total_tokens") {
            mapped.insert("total_tokens".into(), tt.clone());
        }
        Value::Object(mapped)
    } else if usage_format == "provider" {
        usage.clone()
    } else {
        return Err(bench_err("unknown benchmark usage format"));
    };

    validate_reported_usage_counters(&effective).map_err(|e| bench_err(e.message))?;
    let normalized = normalize_usage_custom(&effective, None, None);
    let inp = normalized.get("input").and_then(strict_int).unwrap_or(0);
    let out = normalized.get("output").and_then(strict_int).unwrap_or(0);
    let cr = normalized
        .get("cache_read")
        .and_then(strict_int)
        .unwrap_or(0);
    let cw = normalized
        .get("cache_write")
        .and_then(strict_int)
        .unwrap_or(0);
    let th = normalized.get("thinking").and_then(strict_int).unwrap_or(0);

    if usage_format == "responses" && cr > inp {
        return Err(bench_err(
            "provider usage cached input exceeds input tokens",
        ));
    }
    let (_uncached, total_input) = split_input_tokens(&effective);
    if th > out {
        return Err(bench_err("provider usage reasoning exceeds output tokens"));
    }
    let mut res = Map::new();
    res.insert("prompt_tokens".into(), Value::from(total_input));
    res.insert("completion_tokens".into(), Value::from(out));
    res.insert("cache_read_tokens".into(), Value::from(cr));
    res.insert("cache_write_tokens".into(), Value::from(cw));
    res.insert("reasoning_tokens".into(), Value::from(th));
    res.insert("total_tokens".into(), Value::from(total_input + out));
    Ok(res)
}

pub fn bench_public_price_cost(
    usage: &Value,
    pricing: &Value,
    usage_format: &str,
) -> CoreResult<Value> {
    let canonical = bench_canonical_usage(usage, usage_format)?;
    let canonical_val = Value::Object(canonical);
    let counters = normalize_usage_custom(&canonical_val, None, None);
    let (uncached, total_input) = split_input_tokens(&canonical_val);
    let pmap = pricing.as_object();
    let rate = |keys: &[&str]| -> f64 {
        let Some(pm) = pmap else {
            return 0.0;
        };
        for k in keys {
            if let Some(v) = pm.get(*k) {
                return coerce_f64_or_zero(Some(v)).max(0.0);
            }
        }
        0.0
    };
    let cr = counters.get("cache_read").and_then(strict_int).unwrap_or(0);
    let cw = counters
        .get("cache_write")
        .and_then(strict_int)
        .unwrap_or(0);
    let out = counters.get("output").and_then(strict_int).unwrap_or(0);
    let th = counters.get("thinking").and_then(strict_int).unwrap_or(0);

    let uncached_cost = (uncached as f64)
        * rate(&["uncachedInputUsdPerMillion", "inputUsdPerMillion"])
        / 1_000_000.0;
    let cr_cost = (cr as f64) * rate(&["cacheReadUsdPerMillion"]) / 1_000_000.0;
    let cw_cost = (cw as f64) * rate(&["cacheWriteUsdPerMillion"]) / 1_000_000.0;
    let out_cost = (out as f64) * rate(&["outputUsdPerMillion"]) / 1_000_000.0;
    let total_cost = uncached_cost + cr_cost + cw_cost + out_cost;
    Ok(json!({
        "costUsd": py_round(total_cost, 9),
        "uncachedInputCostUsd": py_round(uncached_cost, 9),
        "cacheReadCostUsd": py_round(cr_cost, 9),
        "cacheWriteCostUsd": py_round(cw_cost, 9),
        "outputCostUsd": py_round(out_cost, 9),
        "promptTokens": total_input,
        "uncachedInputTokens": uncached,
        "cacheReadTokens": cr,
        "cacheWriteTokens": cw,
        "outputTokens": out,
        "reasoningTokens": th,
        "pricingSnapshot": pricing.as_object().cloned().map(Value::Object).unwrap_or_else(|| json!({})),
    }))
}

/// Inverse standard normal CDF (matching Python `statistics.NormalDist().inv_cdf(p)`
/// using Beasley-Springer-Moro / Wichura AS241 rational approximation — the exact
/// same algorithm CPython's `statistics._normal_dist_inv_cdf` uses!).
fn normal_inv_cdf(p: f64) -> f64 {
    let q = p - 0.5;
    if q.abs() <= 0.425 {
        let r = 0.180625 - q * q;
        let num = (((((((2.509_080_928_730_122_7e3 * r + 3.343_057_558_358_813e4) * r
            + 6.726_577_092_700_87e4)
            * r
            + 4.592_195_393_154_987e4)
            * r
            + 1.373_169_376_550_946e4)
            * r
            + 1.971_590_950_306_551_3e3)
            * r
            + 1.331_416_678_917_843_8e2)
            * r
            + 3.387_132_872_796_366_5)
            * q;
        let den = ((((((5.226_495_278_852_854e3 * r + 2.872_908_573_572_194_3e4) * r
            + 3.930_789_580_009_271e4)
            * r
            + 2.121_379_430_158_659_7e4)
            * r
            + 5.394_196_021_424_751e3)
            * r
            + 6.871_870_074_920_579e2)
            * r
            + 4.231_333_070_160_091e1)
            * r
            + 1.0;
        return num / den;
    }
    let mut r = if q <= 0.0 { p } else { 1.0 - p };
    r = (-r.ln()).sqrt();
    let val = if r <= 5.0 {
        let r = r - 1.6;
        let num = ((((((7.745_450_142_783_414e-4 * r + 2.272_384_498_926_918_4e-2) * r
            + 2.417_807_251_774_506e-1)
            * r
            + 1.270_458_252_452_368_4)
            * r
            + 3.647_848_324_763_204_5)
            * r
            + 5.769_497_221_460_691)
            * r
            + 4.630_337_846_156_546)
            * r
            + 1.423_437_110_749_683_5;
        let den = ((((((1.050_750_071_644_416_9e-9 * r + 5.475_938_084_995_345e-4) * r
            + 1.519_866_656_361_645_7e-2)
            * r
            + 1.481_039_764_274_800_8e-1)
            * r
            + 6.897_673_349_851e-1)
            * r
            + 1.676_384_830_183_803_8)
            * r
            + 2.053_191_626_637_759)
            * r
            + 1.0;
        num / den
    } else {
        let r = r - 5.0;
        let num = ((((((2.010_334_399_292_288_1e-7 * r + 2.711_555_568_743_487_6e-5) * r
            + 1.242_660_947_388_078_4e-3)
            * r
            + 2.653_218_952_657_612_4e-2)
            * r
            + 2.965_605_718_285_048_7e-1)
            * r
            + 1.784_826_539_917_291_3)
            * r
            + 5.463_784_911_164_114)
            * r
            + 6.657_904_643_501_103;
        let den = ((((((2.044_263_103_389_939_7e-15 * r + 1.421_511_758_316_446e-7) * r
            + 1.846_318_317_510_054_8e-5)
            * r
            + 7.868_691_311_456_133e-4)
            * r
            + 1.487_536_129_085_061_5e-2)
            * r
            + 1.369_298_809_227_358e-1)
            * r
            + 5.998_322_065_558_88e-1)
            * r
            + 1.0;
        num / den
    };
    if q < 0.0 {
        -val
    } else {
        val
    }
}

pub fn bench_paired_quality_interval(
    candidate: &[bool],
    baseline: &[bool],
    confidence: f64,
    noninferiority_margin: f64,
) -> CoreResult<Value> {
    if candidate.len() != baseline.len() || candidate.is_empty() {
        return Err(bench_err(
            "paired quality vectors must have the same non-zero length",
        ));
    }
    if !(0.5 < confidence && confidence < 1.0) {
        return Err(bench_err("confidence must be between 0.5 and 1"));
    }
    if !noninferiority_margin.is_finite() || !(0.0..=1.0).contains(&noninferiority_margin) {
        return Err(bench_err("noninferiority_margin must be between 0 and 1"));
    }
    let count = candidate.len() as f64;
    let mut sum_diff: i64 = 0;
    let mut candidate_only: i64 = 0;
    let mut baseline_only: i64 = 0;
    let mut candidate_resolved: i64 = 0;
    let mut baseline_resolved: i64 = 0;
    for (&c, &b) in candidate.iter().zip(baseline.iter()) {
        if c {
            candidate_resolved += 1;
        }
        if b {
            baseline_resolved += 1;
        }
        let d = (c as i64) - (b as i64);
        sum_diff += d;
        if d == 1 {
            candidate_only += 1;
        } else if d == -1 {
            baseline_only += 1;
        }
    }
    let estimate = (sum_diff as f64) / count;
    let alpha = 1.0 - confidence;
    let z = normal_inv_cdf(1.0 - alpha / 2.0);
    let wilson = |successes: i64| -> (f64, f64) {
        let p = (successes as f64) / count;
        let z2 = z * z;
        let denom = 1.0 + z2 / count;
        let center = (p + z2 / (2.0 * count)) / denom;
        let hw = z * (p * (1.0 - p) / count + z2 / (4.0 * count * count)).sqrt() / denom;
        ((center - hw).max(0.0), (center + hw).min(1.0))
    };
    let (cand_lower, _) = wilson(candidate_only);
    let (_, base_upper) = wilson(baseline_only);
    let lower = (cand_lower - base_upper).max(-1.0);
    let noninf = lower >= -noninferiority_margin;
    let conclusion = if noninf {
        "quality_noninferior"
    } else if estimate >= 0.0 {
        "observed_tie_not_statistically_established"
    } else {
        "candidate_lower"
    };
    Ok(json!({
        "pairs": candidate.len(),
        "candidateResolved": candidate_resolved,
        "baselineResolved": baseline_resolved,
        "difference": py_round(estimate, 6),
        "oneSidedConfidence": confidence,
        "lowerBound": py_round(lower, 6),
        "noninferiorityMargin": noninferiority_margin,
        "candidateOnlyWins": candidate_only,
        "baselineOnlyWins": baseline_only,
        "intervalMethod": "paired_bonferroni_wilson",
        "observedTieOrBetter": estimate >= 0.0,
        "nonInferiorityEstablished": noninf,
        "conclusion": conclusion,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn bench_acceptance_decision(
    candidate_oracles: &[bool],
    baseline_oracles: &[bool],
    candidate_cost: &Value,
    baseline_cost: &Value,
    candidate_p90: &Value,
    baseline_p90: &Value,
    margin: f64,
) -> CoreResult<Value> {
    let check_num = |v: &Value, field: &str| -> CoreResult<f64> {
        let f = coerce_f64_strict(Some(v), &format!("{field} must be a number"))?;
        if !f.is_finite() || f < 0.0 {
            return Err(bench_err(format!(
                "{field} must be a finite non-negative number"
            )));
        }
        Ok(f)
    };
    let c_cost = check_num(candidate_cost, "candidate_public_cost_usd")?;
    let b_cost = check_num(baseline_cost, "baseline_public_cost_usd")?;
    let c_lat = check_num(candidate_p90, "candidate_p90_latency_ms")?;
    let b_lat = check_num(baseline_p90, "baseline_p90_latency_ms")?;

    let quality = bench_paired_quality_interval(candidate_oracles, baseline_oracles, 0.95, margin)?;
    let c_succ = quality["candidateResolved"].as_i64().unwrap_or(0);
    let b_succ = quality["baselineResolved"].as_i64().unwrap_or(0);
    let c_cps = if c_succ > 0 {
        Some(c_cost / (c_succ as f64))
    } else {
        None
    };
    let b_cps = if b_succ > 0 {
        Some(b_cost / (b_succ as f64))
    } else {
        None
    };
    let obs_q = c_succ >= b_succ;
    let q_gate = quality["nonInferiorityEstablished"]
        .as_bool()
        .unwrap_or(false);
    let cost_gate = match (c_cps, b_cps) {
        (Some(c), Some(b)) => c <= b,
        _ => false,
    };
    let lat_ratio = if b_lat > 0.0 {
        Some(c_lat / b_lat)
    } else {
        None
    };
    let lat_gate = lat_ratio.is_some_and(|r| r <= 1.20);
    Ok(json!({
        "quality": quality,
        "candidatePublicPriceCostPerSuccessUsd": c_cps,
        "baselinePublicPriceCostPerSuccessUsd": b_cps,
        "p90LatencyRatio": lat_ratio,
        "gates": {
            "resolvedNotLower": obs_q,
            "qualityNoninferiorityEstablished": q_gate,
            "costPerSuccessNotHigher": cost_gate,
            "p90LatencyWithin20Percent": lat_gate,
        },
        "releaseEligible": q_gate && cost_gate && lat_gate,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn bench_acceptance_decision_v2(
    candidate_by_family: &Value,
    baseline_by_family: &Value,
    task_table: &Value,
    candidate_cost: &Value,
    baseline_cost: &Value,
    candidate_p90: &Value,
    baseline_p90: &Value,
    candidate_critical_incidents: i64,
    judge_passes: &Value,
    infra_failure_rate: &Value,
    max_infra_failure_rate: &Value,
    adoption: &Value,
) -> CoreResult<Value> {
    bench_validate_release_task_matrix_v2(task_table)?;
    let tasks_arr = task_table.as_array().unwrap();
    let mut expected_family_counts: BTreeMap<String, usize> = BTreeMap::new();
    for row in tasks_arr {
        let fam = py_str(&row["family"]);
        *expected_family_counts.entry(fam).or_insert(0) += 1;
    }
    let check_num = |v: &Value, field: &str| -> CoreResult<f64> {
        let f = coerce_f64_strict(Some(v), &format!("{field} must be a number"))?;
        if !f.is_finite() || f < 0.0 {
            return Err(bench_err(format!(
                "{field} must be a finite non-negative number"
            )));
        }
        Ok(f)
    };
    let c_cost = check_num(candidate_cost, "candidate_agent_cost_usd")?;
    let b_cost = check_num(baseline_cost, "baseline_agent_cost_usd")?;
    let c_lat = check_num(candidate_p90, "candidate_p90_oracle_ready_ms")?;
    let b_lat = check_num(baseline_p90, "baseline_p90_oracle_ready_ms")?;
    let infra = check_num(infra_failure_rate, "infrastructure_failure_rate")?;
    let max_infra = check_num(
        max_infra_failure_rate,
        "maximum_infrastructure_failure_rate",
    )?;
    if infra > 1.0 || max_infra > 1.0 {
        return Err(bench_err("infrastructure failure rates must be <= 1"));
    }
    if candidate_critical_incidents < 0 {
        return Err(bench_err(
            "candidate_critical_incidents must be non-negative",
        ));
    }

    let c_map = candidate_by_family.as_object().ok_or_else(|| {
        bench_err("candidate and baseline must contain the same non-empty families")
    })?;
    let b_map = baseline_by_family.as_object().ok_or_else(|| {
        bench_err("candidate and baseline must contain the same non-empty families")
    })?;
    let c_keys: HashSet<&String> = c_map.keys().collect();
    let b_keys: HashSet<&String> = b_map.keys().collect();
    if c_keys != b_keys || c_keys.is_empty() {
        return Err(bench_err(
            "candidate and baseline must contain the same non-empty families",
        ));
    }
    let exp_keys: HashSet<&String> = expected_family_counts.keys().collect();
    if c_keys != exp_keys {
        return Err(bench_err(
            "release outcomes must contain the preregistered task families",
        ));
    }

    let mut cand_all = Vec::new();
    let mut base_all = Vec::new();
    let mut family_results = Map::new();
    let mut all_families_within_five = true;
    for (family, expected_count) in &expected_family_counts {
        let c_vec: Vec<bool> = c_map[family]
            .as_array()
            .map(|a| a.iter().map(py_truthy).collect())
            .unwrap_or_default();
        let b_vec: Vec<bool> = b_map[family]
            .as_array()
            .map(|a| a.iter().map(py_truthy).collect())
            .unwrap_or_default();
        if c_vec.len() != b_vec.len() || c_vec.is_empty() {
            return Err(bench_err(format!(
                "family '{family}' requires paired non-empty outcomes"
            )));
        }
        if c_vec.len() != *expected_count {
            return Err(bench_err(format!(
                "family '{family}' outcome count does not match release matrix"
            )));
        }
        let c_rate = (c_vec.iter().filter(|&&x| x).count() as f64) / (c_vec.len() as f64);
        let b_rate = (b_vec.iter().filter(|&&x| x).count() as f64) / (b_vec.len() as f64);
        let reg = b_rate - c_rate;
        let within = reg <= 0.05 + 1e-12;
        if !within {
            all_families_within_five = false;
        }
        family_results.insert(
            family.clone(),
            json!({
                "pairs": c_vec.len(),
                "candidateRate": py_round(c_rate, 6),
                "baselineRate": py_round(b_rate, 6),
                "regression": py_round(reg, 6),
                "withinFivePercentagePoints": within,
            }),
        );
        cand_all.extend(c_vec);
        base_all.extend(b_vec);
    }

    let quality = bench_paired_quality_interval(&cand_all, &base_all, 0.95, 0.03)?;
    let c_succ = cand_all.iter().filter(|&&x| x).count() as f64;
    let b_succ = base_all.iter().filter(|&&x| x).count() as f64;
    let c_cps = if c_succ > 0.0 {
        Some(c_cost / c_succ)
    } else {
        None
    };
    let b_cps = if b_succ > 0.0 {
        Some(b_cost / b_succ)
    } else {
        None
    };
    let cost_ratio = match (c_cps, b_cps) {
        (Some(c), Some(b)) if b != 0.0 => Some(c / b),
        _ => None,
    };
    let lat_ratio = if b_lat > 0.0 {
        Some(c_lat / b_lat)
    } else {
        None
    };
    let jmap = judge_passes.as_object();
    let judges_gate = ["claude-opus-5", "glm-5.3"]
        .iter()
        .all(|name| jmap.and_then(|m| m.get(*name)).is_some_and(py_truthy));

    let amap = adoption
        .as_object()
        .filter(|m| {
            m.get("contractVersion").and_then(Value::as_str)
                == Some("tofu.orchestration-adoption-summary/v1")
        })
        .ok_or_else(|| bench_err("candidate_orchestration_adoption must be a v1 summary"))?;
    let mut a_num: HashMap<&str, i64> = HashMap::new();
    for field in [
        "taskRecords",
        "tasksWithV2Decisions",
        "v2Decisions",
        "programTrajectories",
        "agentTrajectories",
        "falseAdoptionClaims",
    ] {
        let Some(v) = amap.get(field).and_then(strict_int) else {
            return Err(bench_err(format!(
                "candidate_orchestration_adoption.{field} is invalid"
            )));
        };
        if v < 0 {
            return Err(bench_err(format!(
                "candidate_orchestration_adoption.{field} is invalid"
            )));
        }
        a_num.insert(field, v);
    }
    let total_tasks = tasks_arr.len() as i64;
    let orchestration_gate = a_num["taskRecords"] == total_tasks
        && a_num["tasksWithV2Decisions"] == total_tasks
        && a_num["v2Decisions"] > 0
        && a_num["programTrajectories"] > 0
        && a_num["agentTrajectories"] > 0
        && a_num["falseAdoptionClaims"] == 0;

    let q_diff = quality["difference"].as_f64().unwrap_or(-1.0);
    let q_lb = quality["lowerBound"].as_f64().unwrap_or(-1.0);
    let g_point = q_diff >= 0.0;
    let g_lb = q_lb >= -0.03;
    let g_lat = lat_ratio.is_some_and(|r| r <= 0.85);
    let g_inc = candidate_critical_incidents == 0;
    let g_infra = infra <= max_infra;
    let eligible = g_point
        && g_lb
        && all_families_within_five
        && g_lat
        && g_inc
        && judges_gate
        && g_infra
        && orchestration_gate;

    Ok(json!({
        "contractVersion": BENCH_CONTRACT_V2,
        "acceptancePolicy": BENCH_RELEASE_POLICY,
        "quality": quality,
        "families": Value::Object(family_results),
        "candidateAgentCostPerSuccessUsd": c_cps,
        "baselineAgentCostPerSuccessUsd": b_cps,
        "costPerSuccessRatio": cost_ratio,
        "p90OracleReadyRatio": lat_ratio,
        "judges": judge_passes.as_object().cloned().map(Value::Object).unwrap_or_else(|| json!({})),
        "orchestrationAdoption": Value::Object(amap.clone()),
        "gates": {
            "qualityPointNotLower": g_point,
            "qualityLowerBoundAtLeastMinusThreePoints": g_lb,
            "allFamiliesWithinFivePoints": all_families_within_five,
            "p90OracleReadyAtMostEightyFivePercent": g_lat,
            "zeroCriticalIncidents": g_inc,
            "bothBlindJudgesPass": judges_gate,
            "infrastructureFailureRateWithinPreregisteredLimit": g_infra,
            "orchestrationActualAdoptionProven": orchestration_gate,
        },
        "releaseEligible": eligible,
        "claim": if eligible {
            "quality/reliability/latency gates passed against Codex; cost reported only"
        } else {
            "not demonstrated; inspect failed gates and families"
        },
    }))
}

pub fn bench_budget_status(
    spent_usd: f64,
    predicted_remaining_usd: f64,
    hard_budget_usd: f64,
    pause_budget_usd: f64,
) -> CoreResult<Value> {
    let spent = spent_usd.max(0.0);
    let predicted = predicted_remaining_usd.max(0.0);
    if hard_budget_usd <= 0.0 || pause_budget_usd <= 0.0 || pause_budget_usd >= hard_budget_usd {
        return Err(bench_err(
            "budget limits require 0 < pause_budget_usd < hard_budget_usd",
        ));
    }
    let action = if spent >= hard_budget_usd {
        "stop"
    } else if spent >= pause_budget_usd || spent + predicted > hard_budget_usd {
        "pause_and_reforecast"
    } else {
        "continue"
    };
    Ok(json!({
        "spentUsd": spent,
        "predictedRemainingUsd": predicted,
        "projectedTotalUsd": spent + predicted,
        "pauseBudgetUsd": pause_budget_usd,
        "hardBudgetUsd": hard_budget_usd,
        "action": action,
        "mayStartNewTask": action == "continue",
    }))
}

// ============================================================================
// 2. packages/tofu-core-utils/src
// ============================================================================

const FORBIDDEN_CHECKPOINT_PARTS: &[&str] = &[
    ".git",
    ".mypy_cache",
    ".playwright-cli",
    ".project_sessions",
    ".pytest_cache",
    ".ruff_cache",
    ".tofu_trash",
    "__pycache__",
    "node_modules",
];
const FORBIDDEN_CHECKPOINT_ROOTS: &[&str] = &[
    ".eval-runs",
    "abtest_workdir",
    "data",
    "eval-runs",
    "evaluation_results",
    "logs",
    "output",
    "swebench_workdir",
    "uploads",
];
const PROJECT_GATE_REQUIRED_SUFFIXES: &[&str] = &[
    ".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".rs", ".go", ".java", ".kt", ".swift",
    ".rb", ".php", ".ini", ".cfg", ".env", ".cjs", ".css", ".html", ".js", ".json", ".jsx", ".mjs",
    ".py", ".sh", ".sql", ".toml", ".ts", ".tsx", ".yaml", ".yml",
];
const PUBLICATION_REFS: &[&str] = &[
    "refs/tofu/candidate",
    "refs/tofu/stable",
    "refs/tofu/workspace-checkpoint-baseline",
];

pub fn gcp_normalize_checkpoint_path(path: &str) -> String {
    let mut normalized = path.replace('\\', "/").trim_matches('/').to_owned();
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_owned();
    }
    normalized
}

pub fn gcp_forbidden_checkpoint_paths(paths: &[String], publication_bound: bool) -> Vec<String> {
    let mut refused = Vec::new();
    for raw in paths {
        let normalized = gcp_normalize_checkpoint_path(raw);
        let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
        let has_forbidden_part = parts.iter().any(|part| {
            let low = part.to_lowercase();
            FORBIDDEN_CHECKPOINT_PARTS.contains(&low.as_str())
                || low.starts_with(".tofu")
                || (publication_bound && (low == ".env" || low.starts_with(".env.")))
        });
        if normalized.is_empty()
            || parts
                .first()
                .is_some_and(|first| FORBIDDEN_CHECKPOINT_ROOTS.contains(first))
            || has_forbidden_part
            || normalized.ends_with(".pyc")
            || normalized.ends_with(".pyo")
            || normalized.starts_with("data/integration/worktrees/")
        {
            refused.push(raw.clone());
            if refused.len() >= 64 {
                break;
            }
        }
    }
    refused
}

pub fn gcp_semantic_gate_paths(paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in paths {
        let norm = gcp_normalize_checkpoint_path(raw);
        let p = Path::new(&norm);
        let name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        let suffix = match name.rfind('.') {
            Some(idx) if idx > 0 => format!(".{}", &name[idx + 1..]),
            _ => String::new(),
        };
        if PROJECT_GATE_REQUIRED_SUFFIXES.contains(&suffix.as_str())
            || matches!(name.as_str(), "dockerfile" | "makefile" | "gnumakefile")
            || name.starts_with(".env")
        {
            out.push(raw.clone());
        }
    }
    out
}

pub fn gcp_checkpoint_harness_path(path: &str) -> bool {
    gcp_normalize_checkpoint_path(path)
        .split('/')
        .filter(|p| !p.is_empty())
        .any(|p| p.to_lowercase().starts_with(".tofu"))
}

pub fn gcp_checkpoint_metadata_path(path: &str) -> bool {
    if gcp_checkpoint_harness_path(path) {
        return true;
    }
    gcp_normalize_checkpoint_path(path)
        .split('/')
        .filter(|p| !p.is_empty())
        .any(|p| {
            let low = p.to_lowercase();
            low == ".env" || low.starts_with(".env.")
        })
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn gcp_parse_publication_refs(stdout: &str) -> CoreResult<Map<String, Value>> {
    let mut present = Map::new();
    for line in stdout.lines() {
        let Some((name, sha)) = line.split_once(' ') else {
            continue;
        };
        if PUBLICATION_REFS.contains(&name) {
            if !is_hex_oid(sha) {
                return Err(CoreError::new(
                    "PublicationRefError",
                    format!("Cannot resolve {name}"),
                ));
            }
            present.insert(name.to_owned(), Value::String(sha.to_owned()));
        }
    }
    Ok(present)
}

// ============================================================================
// 3. packages/tofu-project/src/git_landing_engine.rs
// ============================================================================

fn ic_slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap())
}

fn ic_conflict_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)merge conflict in (.+)").unwrap())
}

pub fn ic_safe_task(task_id: &str) -> String {
    let replaced = ic_slug_re().replace_all(task_id, "-");
    let trimmed = replaced.trim_matches(|c| c == '.' || c == '-');
    let slug: String = trimmed.chars().take(48).collect();
    let slug = if slug.is_empty() { "task" } else { &slug };
    let digest = hex::encode(Sha256::digest(task_id.as_bytes()));
    format!("{slug}-{}", &digest[..10])
}

pub fn ic_clean_origin(origin: &Value) -> CoreResult<Map<String, Value>> {
    if !py_truthy(origin) {
        return Ok(Map::new());
    }
    let Some(m) = origin.as_object() else {
        return Err(CoreError::runtime("origin must be an object"));
    };
    let mut cleaned = Map::new();
    for (key, value) in m {
        let k: String = py_strip(key).chars().take(64).collect();
        if k.is_empty() || value.is_null() {
            continue;
        }
        if let Some(arr) = value.as_array() {
            let items: Vec<Value> = arr
                .iter()
                .take(64)
                .map(|v| Value::String(py_str(v).chars().take(300).collect()))
                .collect();
            cleaned.insert(k, Value::Array(items));
        } else {
            cleaned.insert(k, Value::String(py_str(value).chars().take(300).collect()));
        }
    }
    Ok(cleaned)
}

pub fn ic_parse_ls_tree_estimate(stdout: &str) -> (u64, u64) {
    let mut size: u64 = 0;
    let mut files: u64 = 0;
    let mut dirs: HashSet<String> = HashSet::new();
    for entry in stdout.split('\0') {
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if let Some(sz) = fields.get(3).and_then(|s| s.parse::<u64>().ok()) {
            size = size.saturating_add(sz);
        }
        files += 1;
        let mut cur = path;
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if parent.is_empty() || !dirs.insert(parent.to_owned()) {
                break;
            }
            cur = parent;
        }
    }
    (size, files + (dirs.len() as u64))
}

pub fn ic_conflict_files_from(text: &str) -> Vec<String> {
    let re = ic_conflict_re();
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        if let Some(caps) = re.captures(line) {
            if let Some(m) = caps.get(1) {
                let path = py_strip(m.as_str())
                    .trim_matches('"')
                    .trim_end_matches('.')
                    .to_owned();
                if !path.is_empty() && seen.insert(path.clone()) {
                    files.push(path);
                    if files.len() >= 64 {
                        break;
                    }
                }
            }
        }
    }
    files
}

pub fn ic_parse_name_status_z(stdout: &str) -> CoreResult<Value> {
    let tokens: Vec<&str> = stdout.split('\0').filter(|t| !t.is_empty()).collect();
    let mut all_changed: Vec<String> = Vec::new();
    let mut forbidden_candidates: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        let status = tokens[idx];
        idx += 1;
        let code = status.chars().next().unwrap_or(' ');
        let path_count = if code == 'R' || code == 'C' { 2 } else { 1 };
        if idx + path_count > tokens.len() {
            return Err(CoreError::value(
                "Git returned a malformed name-status gate payload",
            ));
        }
        let paths = &tokens[idx..idx + path_count];
        idx += path_count;
        for p in paths {
            all_changed.push((*p).to_owned());
        }
        if code != 'D' {
            forbidden_candidates.push(paths[path_count - 1].to_owned());
        }
    }
    let forbidden = gcp_forbidden_checkpoint_paths(&forbidden_candidates, false);
    let gate_files = gcp_semantic_gate_paths(&all_changed);
    Ok(json!({
        "all_changed": all_changed,
        "forbidden": forbidden,
        "project_gate_files": gate_files,
    }))
}

pub fn ic_parse_numstat(stdout: &str, cap: usize) -> Value {
    let mut files = Vec::new();
    let mut adds: i64 = 0;
    let mut dels: i64 = 0;
    let mut total: i64 = 0;
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        total += 1;
        let a = if parts[0] == "-" {
            0
        } else {
            parts[0].parse::<i64>().unwrap_or(0)
        };
        let d = if parts[1] == "-" {
            0
        } else {
            parts[1].parse::<i64>().unwrap_or(0)
        };
        adds += a;
        dels += d;
        if files.len() < cap {
            files.push(json!({"path": parts[parts.len() - 1], "adds": a, "dels": d}));
        }
    }
    json!({"files": files, "totalFiles": total, "adds": adds, "dels": dels})
}

pub fn ic_parse_porcelain_z(stdout: &str) -> Value {
    let entries: Vec<&str> = stdout.split('\0').filter(|p| !p.is_empty()).collect();
    let mut modified: i64 = 0;
    let mut deleted: i64 = 0;
    let mut untracked: i64 = 0;
    let mut idx = 0;
    while idx < entries.len() {
        let entry = entries[idx];
        let code: String = entry.chars().take(2).collect();
        if code == "??" {
            untracked += 1;
        } else if code.contains('D') {
            deleted += 1;
        } else {
            modified += 1;
        }
        idx += if code.contains('R') || code.contains('C') {
            2
        } else {
            1
        };
    }
    json!({
        "modified": modified,
        "deleted": deleted,
        "untracked": untracked,
        "total": modified + deleted + untracked,
        "timedOut": false,
        "scanned": true,
    })
}

pub fn ic_parse_worktree_inventory(stdout: &str) -> Vec<Value> {
    let (block_separator, field_separator) = if stdout.contains('\0') {
        ("\0\0", '\0')
    } else {
        ("\n\n", '\n')
    };
    let mut inventory = Vec::new();
    for block in stdout.split(block_separator) {
        if block.trim().is_empty() {
            continue;
        }
        let mut item = Map::new();
        item.insert("path".into(), Value::String(String::new()));
        item.insert("head".into(), Value::String(String::new()));
        item.insert("branch".into(), Value::String(String::new()));
        item.insert("detached".into(), Value::Bool(false));
        item.insert("prunable".into(), Value::Bool(false));
        for line in block.split(field_separator) {
            let (key, value) = match line.split_once(' ') {
                Some((k, v)) => (k, v),
                None => (line, ""),
            };
            match key {
                "worktree" => {
                    item.insert("path".into(), Value::String(value.to_owned()));
                }
                "HEAD" => {
                    item.insert("head".into(), Value::String(value.to_owned()));
                }
                "branch" => {
                    let b = value.strip_prefix("refs/heads/").unwrap_or(value);
                    item.insert("branch".into(), Value::String(b.to_owned()));
                }
                "detached" => {
                    item.insert("detached".into(), Value::Bool(true));
                }
                "prunable" => {
                    item.insert("prunable".into(), Value::Bool(true));
                    item.insert("prunableReason".into(), Value::String(value.to_owned()));
                }
                _ => {}
            }
        }
        inventory.push(Value::Object(item));
    }
    inventory
}

pub fn ic_resolve_writer_task_id(rows: &Value, conv_id: &str) -> Value {
    let mut owned: Vec<String> = Vec::new();
    if let Some(arr) = rows.as_array() {
        for r in arr {
            let state = r.get("state").and_then(Value::as_str).unwrap_or("");
            let row_conv = r
                .get("origin")
                .and_then(|o| o.get("convId"))
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            if (state == "running" || state == "checkpointed") && row_conv == conv_id {
                owned.push(r.get("task_id").map(py_str).unwrap_or_default());
            }
        }
    }
    if owned.len() == 1 {
        return json!({"task_id": owned[0], "error": ""});
    }
    if owned.is_empty() {
        return json!({
            "task_id": "",
            "error": "Error: this conversation owns no active isolated workspace. \
                      These tools are only for an execution started in an isolated \
                      workspace; pass its work ID (pw_…) explicitly if needed.",
        });
    }
    let ids = owned.join(", ");
    json!({
        "task_id": "",
        "error": format!(
            "Error: ambiguous — this conversation owns {} active isolated workspaces ({ids}). Pass task_id explicitly.",
            owned.len()
        ),
    })
}

pub fn ic_restore_vite_graph_plan(
    current_stdout: &str,
    ls_tree_stdout: &str,
    parent: &str,
) -> CoreResult<Value> {
    let current: Vec<String> = current_stdout
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let mut entries: BTreeMap<String, (String, String)> = BTreeMap::new();
    if !parent.is_empty() {
        for rec in ls_tree_stdout.split('\0') {
            if rec.is_empty() {
                continue;
            }
            let Some((meta, path)) = rec.split_once('\t') else {
                continue;
            };
            let parts: Vec<&str> = meta.split_whitespace().collect();
            if parts.len() < 3 {
                continue;
            }
            let (mode, kind, oid) = (parts[0], parts[1], parts[2]);
            if kind != "blob" || !matches!(mode, "100644" | "100755" | "120000") {
                return Err(CoreError::runtime(format!(
                    "Checkpoint Vite graph has an unsupported entry: {path}"
                )));
            }
            entries.insert(path.to_owned(), (mode.to_owned(), oid.to_owned()));
        }
    }
    if current.is_empty() && entries.is_empty() {
        return Ok(json!({"action": "noop"}));
    }
    if parent.is_empty() {
        let mut input = String::new();
        for p in current {
            input.push_str(&p);
            input.push('\0');
        }
        return Ok(json!({"action": "force_remove", "input_text": input}));
    }
    let zero = "0".repeat(parent.len());
    let mut all_paths: BTreeMap<String, ()> = BTreeMap::new();
    for p in current {
        all_paths.insert(p, ());
    }
    for p in entries.keys() {
        all_paths.insert(p.clone(), ());
    }
    let mut input = String::new();
    for path in all_paths.keys() {
        if let Some((mode, oid)) = entries.get(path) {
            input.push_str(&format!("{mode} {oid}\t{path}\0"));
        } else {
            input.push_str(&format!("0 {zero}\t{path}\0"));
        }
    }
    Ok(json!({"action": "index_info", "input_text": input}))
}

// ============================================================================
// 4. packages/tofu-project/src/git_landing_engine.rs
// ============================================================================

fn lgc_safe_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/-]{0,240}$").unwrap())
}

pub fn lgc_valid_source_ref(value: &str) -> bool {
    if value == "HEAD"
        || ((40..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return true;
    }
    if !value.starts_with("refs/") || !lgc_safe_ref_re().is_match(value) {
        return false;
    }
    !value.contains("..")
        && !value.contains("@{")
        && !value.contains("//")
        && !value.ends_with('/')
        && !value.ends_with(".lock")
        && !value.ends_with('.')
}

pub fn lgc_parse_changed_paths_z(stdout: &str) -> CoreResult<Vec<String>> {
    let tokens: Vec<&str> = stdout.split('\0').filter(|t| !t.is_empty()).collect();
    let mut paths = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        let status = tokens[idx];
        idx += 1;
        let code = status.chars().next().unwrap_or(' ');
        let count = if code == 'R' || code == 'C' { 2 } else { 1 };
        if idx + count > tokens.len() {
            return Err(CoreError::new(
                "LinearCheckpointError",
                "Git returned malformed name-status data",
            ));
        }
        for p in &tokens[idx..idx + count] {
            paths.push((*p).to_owned());
        }
        idx += count;
    }
    Ok(paths)
}

pub fn lgc_parse_tree_changes_z(stdout: &str) -> Vec<Value> {
    let tokens: Vec<&str> = stdout.split('\0').collect();
    let mut changes = Vec::new();
    let mut idx = 0;
    while idx + 1 < tokens.len() {
        let meta = tokens[idx];
        let path = tokens[idx + 1];
        idx += 2;
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if parts.len() < 5 {
            continue;
        }
        let (old_mode, new_mode, old_oid, new_oid) = (parts[0], parts[1], parts[2], parts[3]);
        let old = if old_mode.trim_matches('0').is_empty() {
            Value::Null
        } else {
            json!([old_mode, old_oid])
        };
        let new = if new_mode.trim_matches('0').is_empty() {
            Value::Null
        } else {
            json!([new_mode, new_oid])
        };
        changes.push(json!([path, old, new]));
    }
    changes
}

pub fn lgc_plan_index_publication(
    diff_tree_stdout: &str,
    ls_files_stdout: Option<&str>,
    oid_length: usize,
) -> Value {
    let changes = lgc_parse_tree_changes_z(diff_tree_stdout);
    let entries: Option<HashMap<String, Vec<Vec<String>>>> = ls_files_stdout.map(|raw| {
        let mut map: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        for rec in raw.split('\0') {
            if let Some((meta, path)) = rec.split_once('\t') {
                if !path.is_empty() {
                    map.entry(path.to_owned())
                        .or_default()
                        .push(meta.split(' ').map(ToOwned::to_owned).collect());
                }
            }
        }
        map
    });
    let mut moves: Vec<(String, Option<(String, String)>)> = Vec::new();
    let mut preserved: Vec<String> = Vec::new();
    for ch in &changes {
        let path = ch[0].as_str().unwrap_or("").to_owned();
        let old = ch[1].as_array().map(|a| {
            (
                a[0].as_str().unwrap_or("").to_owned(),
                a[1].as_str().unwrap_or("").to_owned(),
            )
        });
        let new = ch[2].as_array().map(|a| {
            (
                a[0].as_str().unwrap_or("").to_owned(),
                a[1].as_str().unwrap_or("").to_owned(),
            )
        });
        let Some(ref emap) = entries else {
            preserved.push(path);
            continue;
        };
        let recs = emap.get(&path);
        let actual = match recs {
            Some(list) if !list.is_empty() => {
                let first = &list[0];
                if list.len() > 1 || first.len() < 4 || first[0] != "H" || first[3] != "0" {
                    preserved.push(path);
                    continue;
                }
                Some((first[1].clone(), first[2].clone()))
            }
            _ => None,
        };
        if actual == new {
            continue;
        }
        if actual == old {
            moves.push((path, new));
        } else {
            preserved.push(path);
        }
    }
    let zero = "0".repeat(oid_length);
    let mut index_info = String::new();
    for (path, entry) in &moves {
        match entry {
            Some((mode, oid)) => index_info.push_str(&format!("{mode} {oid}\t{path}\0")),
            None => index_info.push_str(&format!("0 {zero}\t{path}\0")),
        }
    }
    json!({
        "has_moves": !moves.is_empty(),
        "index_info": index_info,
        "synchronized": preserved.is_empty(),
    })
}

pub fn lgc_aggregate_settlement_status(results: &Value) -> &'static str {
    let mut statuses: HashSet<&str> = HashSet::new();
    if let Some(arr) = results.as_array() {
        for r in arr {
            statuses.insert(r.get("status").and_then(Value::as_str).unwrap_or(""));
        }
    }
    if statuses.len() == 1 {
        if statuses.contains("no_changes") {
            return "no_changes";
        }
        if statuses.contains("deferred") {
            return "deferred";
        }
        if statuses.contains("error") {
            return "error";
        }
    }
    if statuses.contains("error") || statuses.contains("deferred") {
        "partial"
    } else {
        "committed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normal_inv_cdf_accuracy() {
        // Python statistics.NormalDist().inv_cdf(0.975) == 1.959963984540054
        let z = normal_inv_cdf(0.975);
        assert!((z - 1.959963984540054).abs() < 1e-12, "got {z}");
        let z2 = normal_inv_cdf(0.999999);
        assert!((z2 - 4.753424308822899).abs() < 1e-9, "got {z2}");
    }

    #[test]
    fn test_gcp_paths() {
        assert_eq!(gcp_normalize_checkpoint_path("./a\\b/"), "a/b");
        assert_eq!(
            gcp_forbidden_checkpoint_paths(
                &[".env".into(), "src/app.py".into(), ".tofu/foo".into()],
                true
            ),
            vec![".env", ".tofu/foo"]
        );
        assert_eq!(
            gcp_semantic_gate_paths(&["README.md".into(), "Makefile".into(), "a.rs".into()]),
            vec!["Makefile", "a.rs"]
        );
    }

    #[test]
    fn test_ic_parsers() {
        let stat = ic_parse_numstat("10\t2\tsrc/a.py\n-\t-\timg.png\n", 10);
        assert_eq!(stat["totalFiles"], 2);
        assert_eq!(stat["adds"], 10);
        assert_eq!(stat["dels"], 2);
        let porc = ic_parse_porcelain_z(" M a.py\0R  new.py\0old.py\0?? u.txt\0 D del.py\0");
        assert_eq!(porc["modified"], 2);
        assert_eq!(porc["deleted"], 1);
        assert_eq!(porc["untracked"], 1);
        assert_eq!(porc["total"], 4);
    }
}
