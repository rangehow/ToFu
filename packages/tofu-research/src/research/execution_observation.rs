//! Complete producer execution state retained independently of output previews
//! (ports `lib/research/execution_observation.py`).

use crate::error::{ResearchError, ResearchResult};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub fn map_raw_state(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "planned" => Some("planned"),
        "queued" | "pending" | "submitted" | "accepted" => Some("queued"),
        "running" | "in_progress" => Some("running"),
        "completed" | "done" | "succeeded" => Some("completed"),
        "failed" | "error" | "rejected" | "cancelled" | "canceled" | "aborted" => Some("failed"),
        _ => None,
    }
}

pub fn is_canonical_state(s: &str) -> bool {
    matches!(s, "planned" | "queued" | "running" | "completed" | "failed")
}

/// Validates against `#/$defs/executionObservation`:
/// additionalProperties: false, required: ["state"],
/// state in {planned, queued, running, completed, failed},
/// optional job_id: string 1..=240, optional provider_scope: string 1..=300.
pub fn normalize_execution_observation(value: &Value) -> ResearchResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid Research execution observation",
        ));
    };
    for (k, v) in obj {
        match k.as_str() {
            "state" => {
                if !v.as_str().map(is_canonical_state).unwrap_or(false) {
                    return Err(ResearchError::value_error(
                        "Invalid Research execution observation",
                    ));
                }
            }
            "job_id" => {
                let Some(s) = v.as_str() else {
                    return Err(ResearchError::value_error(
                        "Invalid Research execution observation",
                    ));
                };
                let len = s.chars().count();
                if !(1..=240).contains(&len) {
                    return Err(ResearchError::value_error(
                        "Invalid Research execution observation",
                    ));
                }
            }
            "provider_scope" => {
                let Some(s) = v.as_str() else {
                    return Err(ResearchError::value_error(
                        "Invalid Research execution observation",
                    ));
                };
                let len = s.chars().count();
                if !(1..=300).contains(&len) {
                    return Err(ResearchError::value_error(
                        "Invalid Research execution observation",
                    ));
                }
            }
            _ => {
                return Err(ResearchError::value_error(
                    "Invalid Research execution observation",
                ));
            }
        }
    }
    if !obj.contains_key("state") {
        return Err(ResearchError::value_error(
            "Invalid Research execution observation",
        ));
    }
    Ok(value.clone())
}

pub fn extract_execution_observation(payload: &Value) -> Option<Value> {
    let obj = payload.as_object()?;
    let containers: [(&str, Option<&Value>); 4] = [
        ("job", obj.get("job")),
        ("result", obj.get("result")),
        ("data", obj.get("data")),
        ("", Some(payload)),
    ];
    for (container, cand_opt) in containers {
        let Some(cand) = cand_opt.and_then(Value::as_object) else {
            continue;
        };
        let identifiers: &[&str] = if container == "job" {
            &["job_id", "remote_job_id", "id"]
        } else {
            &["job_id", "remote_job_id"]
        };
        let job_id = identifiers.iter().find_map(|key| {
            cand.get(*key).and_then(Value::as_str).and_then(|s| {
                if !s.trim().is_empty() && s.chars().count() <= 240 {
                    Some(s.to_string())
                } else {
                    None
                }
            })
        });
        let mut state = ["execution_status", "job_status", "state", "status"]
            .iter()
            .find_map(|key| {
                cand.get(*key).and_then(|v| {
                    let s = match v {
                        Value::String(st) => st.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    map_raw_state(&s)
                })
            });
        if state.is_none()
            && (container == "job"
                || cand.contains_key("job_id")
                || cand.contains_key("remote_job_id"))
        {
            state = Some("planned");
        }
        if let Some(st) = state {
            let mut obs = Map::new();
            obs.insert("state".into(), Value::String(st.to_string()));
            if let Some(jid) = job_id {
                obs.insert("job_id".into(), Value::String(jid));
            }
            return Some(Value::Object(obs));
        }
    }
    None
}

pub fn provider_scope_for_tool(tool: &str, bindings: &[Value]) -> String {
    for row in bindings {
        if let Some(obj) = row.as_object() {
            if obj.get("tool").and_then(Value::as_str) == Some(tool) {
                if let Some(prov) = obj.get("provider").and_then(Value::as_str) {
                    if !prov.is_empty() {
                        return format!("provider:{prov}");
                    }
                }
            }
        }
    }
    let parts: Vec<&str> = tool.splitn(3, "__").collect();
    if parts.len() == 3 && parts[0] == "mcp" && !parts[1].is_empty() {
        return format!("mcp:{}", parts[1]);
    }
    format!("tool:{tool}")
}

#[derive(Debug, Clone)]
pub struct ExecutionStateReducer {
    jobs: HashMap<(String, String), String>,
    last: String,
}

impl Default for ExecutionStateReducer {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionStateReducer {
    pub fn new() -> Self {
        Self {
            jobs: HashMap::new(),
            last: "planned".to_string(),
        }
    }

    pub fn observe(&mut self, receipt: &Value, state: &str) -> ResearchResult<()> {
        if !is_canonical_state(state) {
            return Err(ResearchError::value_error(
                "Invalid Research reduced execution state",
            ));
        }
        if let Some(robj) = receipt.as_object() {
            if robj.get("status").and_then(Value::as_str) == Some("done") {
                if let Some(obs_raw) = robj.get("execution_observation") {
                    if obs_raw.is_object() {
                        let obs = normalize_execution_observation(obs_raw)?;
                        if let Some(job_id) = obs.get("job_id").and_then(Value::as_str) {
                            if !job_id.is_empty() {
                                if obs.get("state").and_then(Value::as_str) != Some(state) {
                                    return Err(ResearchError::value_error(
                                        "Research reduced state conflicts with producer observation",
                                    ));
                                }
                                let scope = obs
                                    .get("provider_scope")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| {
                                        let tool =
                                            robj.get("tool").and_then(Value::as_str).unwrap_or("");
                                        provider_scope_for_tool(tool, &[])
                                    });
                                let key = (scope, job_id.to_string());
                                if state == "completed" {
                                    self.jobs.remove(&key);
                                } else {
                                    self.jobs.insert(key, state.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        self.last = state.to_string();
        Ok(())
    }

    pub fn retained_jobs(&self) -> usize {
        self.jobs.len()
    }

    pub fn status(&self) -> &str {
        let states: HashSet<&str> = self.jobs.values().map(String::as_str).collect();
        for priority in ["running", "queued", "planned", "failed"] {
            if states.contains(priority) {
                return priority;
            }
        }
        &self.last
    }
}

pub fn reduce_execution_state(receipt_states: &[(Value, String)]) -> ResearchResult<String> {
    let mut reducer = ExecutionStateReducer::new();
    for (receipt, state) in receipt_states {
        reducer.observe(receipt, state)?;
    }
    Ok(reducer.status().to_string())
}

pub fn receipt_execution_status(receipt: &Value, remote: bool) -> ResearchResult<String> {
    let status = receipt.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "error" || status == "rejected" {
        return Ok("failed".to_string());
    }
    if status != "done" {
        return Ok("planned".to_string());
    }
    let observed = receipt
        .get("result_excerpt")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    if let Some(execution) = receipt.get("execution_observation") {
        if !execution.is_null() {
            let norm = normalize_execution_observation(execution)?;
            return Ok(norm["state"].as_str().unwrap_or("planned").to_string());
        }
    }
    if let Some(ref obs) = observed {
        if let Some(legacy) = extract_execution_observation(obs) {
            return Ok(legacy["state"].as_str().unwrap_or("planned").to_string());
        }
    }
    Ok(if remote { "planned" } else { "completed" }.to_string())
}

pub struct ExecutionStateParser {
    evidence_tools: HashSet<String>,
    remote_tools: HashSet<String>,
}

impl ExecutionStateParser {
    pub fn new(bindings: &[Value], run_command_effective_name: &str) -> Self {
        let mut evidence_tools = HashSet::new();
        evidence_tools.insert("run_command".to_string());
        if !run_command_effective_name.is_empty() {
            evidence_tools.insert(run_command_effective_name.to_string());
        }
        let mut remote_tools = HashSet::new();
        for row in bindings {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let cap = obj.get("capability").and_then(Value::as_str).unwrap_or("");
            let tool = obj.get("tool").and_then(Value::as_str).unwrap_or("");
            if matches!(
                cap,
                "experiment.execute"
                    | "experiment.status"
                    | "experiment.artifacts"
                    | "compute.submit"
                    | "compute.status"
                    | "evaluation.run"
            ) {
                evidence_tools.insert(tool.to_string());
            }
            if matches!(
                cap,
                "compute.submit" | "compute.status" | "experiment.status"
            ) {
                remote_tools.insert(tool.to_string());
            }
        }
        Self {
            evidence_tools,
            remote_tools,
        }
    }

    pub fn parse(&self, receipt: &Value) -> ResearchResult<Option<String>> {
        let tool = receipt.get("tool").and_then(Value::as_str).unwrap_or("");
        let has_job_id = receipt
            .get("execution_observation")
            .and_then(Value::as_object)
            .and_then(|o| o.get("job_id"))
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if self.evidence_tools.contains(tool) || has_job_id {
            let remote = self.remote_tools.contains(tool);
            return Ok(Some(receipt_execution_status(receipt, remote)?));
        }
        Ok(None)
    }
}

pub fn iter_execution_states(
    receipts: &[Value],
    bindings: &[Value],
    run_command_effective_name: &str,
) -> ResearchResult<Vec<(Value, String)>> {
    let parser = ExecutionStateParser::new(bindings, run_command_effective_name);
    let mut out = Vec::new();
    for r in receipts {
        if let Some(st) = parser.parse(r)? {
            out.push((r.clone(), st));
        }
    }
    Ok(out)
}

pub fn execution_states_to_json(pairs: &[(Value, String)]) -> Value {
    Value::Array(pairs.iter().map(|(r, s)| json!([r, s])).collect())
}
