//! Scientific research-program contract normalization, readiness, history archive
//! aggregates, receipt-page & source-index pure validation
//! (ports `packages/tofu-research/src/research`, pure domain of `packages/tofu-research/src/research`,
//! `packages/tofu-research/src/research`, and `packages/tofu-research/src/research`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    add_hex256_mod, as_exact_i64, canonical_digest, canonical_json_sorted, canonical_json_unsorted,
    is_hex64, sha256_hex, truncate_chars,
};
use crate::research::decisions::{
    authoritative, effective_outcome, has_unresolved_evidence, manuscript_audit,
    normalize_portfolio, receipt_outcome_consistent, research_decision, value_to_str_or_empty,
};
use crate::research::execution_observation::{is_canonical_state, normalize_execution_observation};
use crate::research::observation_audit::{
    normalize_decision_rule, normalize_measurement_scope, normalize_observation_format,
    AUDIT_VERSION as OBSERVATION_AUDIT_VERSION, CHECKS as AUDIT_CHECKS,
};
use crate::research::science_reduction::normalize_receipt_evidence;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use url::Url;

pub const PROGRAM_CONTRACT_VERSION: &str = "tofu.research-program/v1";
pub const MAX_PROGRAM_BYTES: usize = 640 * 1024;
pub const MAX_BINDINGS: usize = 24;
pub const MAX_RUNS: usize = 32;
pub const MAX_TOOL_RECEIPTS: usize = 64;
pub const MAX_CLAIMS: usize = 32;
pub const MAX_VISUALS: usize = 24;
pub const MAX_TEXT: usize = 12_000;
pub const PAGE_RUNS: usize = 16;
pub const ROLLOVER_RUNS: usize = 24;
pub const WORKING_RUNS: usize = 16;
pub const OUTCOMES: [&str; 3] = ["supported", "refuted", "inconclusive"];

fn re_capability() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(literature|experiment|compute|evaluation|figure|manuscript|publication)\.[a-z0-9_.-]+$")
            .expect("valid static regex: capability")
    })
}

fn re_source_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9_./-]{1,240}$").expect("valid static regex: source_path")
    })
}

fn text_field(value: Option<&Value>, maximum: usize) -> String {
    let raw = value.map(value_to_str_or_empty).unwrap_or_default();
    truncate_chars(raw.trim(), maximum)
}

fn integer_field(value: Option<&Value>, minimum: i64) -> i64 {
    let Some(v) = value else {
        return minimum;
    };
    match v {
        Value::Bool(_) | Value::Null => minimum,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.max(minimum)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX).max(minimum)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    (f.trunc() as i64).max(minimum)
                } else {
                    minimum
                }
            } else {
                minimum
            }
        }
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0).max(minimum),
        _ => minimum,
    }
}

fn public_http_url(value: Option<&Value>) -> String {
    let candidate = text_field(value, 2_000);
    if candidate.is_empty() {
        return String::new();
    }
    let Ok(parsed) = Url::parse(&candidate) else {
        return String::new();
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    if (scheme != "http" && scheme != "https") || parsed.host_str().is_none() {
        return String::new();
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return String::new();
    }
    candidate
}

fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            if comps.last().map(|&c| c != "..").unwrap_or(false) {
                comps.pop();
            } else {
                comps.push("..");
            }
        } else {
            comps.push(comp);
        }
    }
    if comps.is_empty() {
        ".".to_string()
    } else {
        comps.join("/")
    }
}

pub fn normalize_source_path(value: &Value) -> String {
    let raw = value_to_str_or_empty(value).trim().replace('\\', "/");
    if raw.is_empty() || raw.starts_with('/') || !re_source_path().is_match(&raw) {
        return String::new();
    }
    let normalized = posix_normpath(&raw);
    if normalized == "." || normalized == ".." || normalized.starts_with("../") {
        return String::new();
    }
    normalized
}

pub fn source_tree_digest(source_files: &Value) -> String {
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Some(arr) = source_files.as_array() {
        for row in arr {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let path = normalize_source_path(obj.get("path").unwrap_or(&Value::Null));
            if !path.is_empty() {
                let content = obj
                    .get("content")
                    .map(value_to_str_or_empty)
                    .unwrap_or_default();
                rows.push((path, content));
            }
        }
    }
    rows.sort();
    let arr: Vec<Value> = rows.into_iter().map(|(p, c)| json!([p, c])).collect();
    let payload = canonical_json_unsorted(&Value::Array(arr));
    sha256_hex(payload.as_bytes())
}

// ── Source-index & receipt-page pure validators ─────────────────────────────

pub fn empty_source_index_reference(version: i64) -> Value {
    json!({"version": version, "root": "", "count": 0})
}

pub fn normalize_source_index_reference(value: &Value) -> ResearchResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid Research receipt source index",
        ));
    };
    if obj.len() != 3
        || !obj.contains_key("version")
        || !obj.contains_key("root")
        || !obj.contains_key("count")
    {
        return Err(ResearchError::value_error(
            "Invalid Research receipt source index",
        ));
    }
    let ver = as_exact_i64(&obj["version"])
        .ok_or_else(|| ResearchError::value_error("Invalid Research receipt source index"))?;
    if ver != 0 && ver != 1 {
        return Err(ResearchError::value_error(
            "Invalid Research receipt source index",
        ));
    }
    let count = as_exact_i64(&obj["count"])
        .ok_or_else(|| ResearchError::value_error("Invalid Research receipt source index"))?;
    if count < 0 {
        return Err(ResearchError::value_error(
            "Invalid Research receipt source index",
        ));
    }
    let root = obj["root"]
        .as_str()
        .ok_or_else(|| ResearchError::value_error("Invalid Research receipt source index"))?;
    if !root.is_empty() && !is_hex64(root) {
        return Err(ResearchError::value_error(
            "Invalid Research receipt source index",
        ));
    }
    if (!root.is_empty()) != (count > 0) || (ver == 0 && count > 0) {
        return Err(ResearchError::value_error(
            "Invalid Research receipt source index",
        ));
    }
    Ok(Value::Object(obj.clone()))
}

pub fn receipt_source_key(row: &Value) -> Option<String> {
    let obj = row.as_object()?;
    let task = obj.get("source_task_id").and_then(Value::as_str)?;
    let call = obj.get("call_id").and_then(Value::as_str)?;
    if task.is_empty() || call.is_empty() {
        return None;
    }
    Some(canonical_digest(&json!([task, call])))
}

pub fn receipt_source_digest(row: &Value) -> ResearchResult<String> {
    let obj = row
        .as_object()
        .ok_or_else(|| ResearchError::value_error("Invalid receipt"))?;
    let mut cleaned = Map::new();
    for (k, v) in obj {
        if k != "observed_at" {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    Ok(canonical_digest(&Value::Object(cleaned)))
}

pub fn empty_receipt_page_reference() -> Value {
    json!({"head": "", "count": 0})
}

pub fn normalize_receipt_page_reference(value: &Value) -> ResearchResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    };
    if obj.len() != 2 || !obj.contains_key("head") || !obj.contains_key("count") {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    }
    let head = obj["head"]
        .as_str()
        .ok_or_else(|| ResearchError::value_error("Invalid Research receipt page reference"))?;
    if !head.is_empty() && !is_hex64(head) {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    }
    // Note: receipt_pages checks schema first (allowing integral float), then checks exact int
    let Some(count_val) = obj.get("count") else {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    };
    if count_val.is_boolean() || !count_val.is_number() {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    }
    let count_f = count_val.as_f64().unwrap_or(-1.0);
    if !count_f.is_finite() || count_f < 0.0 || count_f.fract() != 0.0 {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    }
    let count_num = count_f as i64;
    if (head.is_empty() && count_num != 0) || (!head.is_empty() && count_num < 1) {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page reference",
        ));
    }
    if as_exact_i64(count_val).is_none() {
        return Err(ResearchError::value_error(
            "Invalid Research receipt page count",
        ));
    }
    Ok(value.clone())
}

/// Prove the immutable head of a scoped receipt chain before serving its run.
pub fn validate_receipt_page(row: &Value, reference: &Value) -> ResearchResult<()> {
    // Historical receipt-page format.
    const PAGE_BYTES: usize = 128 * 1024;
    const PAGE_RECEIPTS: usize = 32;
    let invalid = || ResearchError::value_error("Research receipt page is missing or invalid");
    let reference = normalize_receipt_page_reference(reference)?;
    let page = &row["value"];
    let receipts = page["receipts"].as_array().ok_or_else(invalid)?;
    let count = page["count"].as_u64().ok_or_else(invalid)?;
    let previous = normalize_receipt_page_reference(&page["previous"])?;
    if row["version"].as_i64() != Some(1)
        || page.as_object().is_none_or(|value| value.len() != 3)
        || reference["count"].as_u64() != Some(count)
        || !(1..=PAGE_RECEIPTS).contains(&receipts.len())
        || previous["count"]
            .as_u64()
            .and_then(|value| value.checked_add(receipts.len() as u64))
            != Some(count)
    {
        return Err(invalid());
    }
    let encoded = crate::json_util::canonical_json_sorted(page);
    if encoded.len() > PAGE_BYTES
        || reference["head"] != crate::json_util::sha256_hex(encoded.as_bytes())
        || normalize_tool_receipts(&page["receipts"])? != *receipts
    {
        return Err(invalid());
    }
    Ok(())
}

/// Read proof for the stored receipt-progress checkpoint and its index roots.
/// The receipt boundary must agree with the run selected by the workspace.
pub fn validate_receipt_progress<'a>(
    row: &'a Value,
    pointer: &str,
    expected_receipt_history: &Value,
) -> ResearchResult<(&'a str, &'a str)> {
    let invalid =
        || ResearchError::value_error("Research receipt progress checkpoint is missing or invalid");
    let checkpoint = &row["value"];
    let index = checkpoint["index"].as_object().ok_or_else(invalid)?;
    let history = normalize_receipt_page_reference(&checkpoint["receipt_history"])?;
    let receipts = index
        .get("receipts")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)?;
    if row["version"].as_i64() != Some(1)
        || checkpoint.as_object().is_none_or(|value| value.len() != 3)
        || checkpoint["version"].as_i64() != Some(1)
        || index.len() != 5
        || history != *expected_receipt_history
        || history["count"].as_u64() != Some(receipts)
        || canonical_digest(checkpoint) != pointer
        || !index
            .get("last_state")
            .and_then(Value::as_str)
            .is_some_and(is_canonical_state)
    {
        return Err(invalid());
    }

    let sources = index.get("sources").ok_or_else(invalid)?;
    let jobs = index.get("jobs").ok_or_else(invalid)?;
    normalize_source_index_reference(sources)?;
    normalize_source_index_reference(jobs)?;
    let counts = index
        .get("job_counts")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let total = counts
        .iter()
        .try_fold(0u64, |sum, (state, count)| {
            if !is_canonical_state(state) {
                return None;
            }
            sum.checked_add(count.as_u64()?)
        })
        .ok_or_else(invalid)?;
    if sources["version"].as_i64() != Some(1)
        || jobs["version"].as_i64() != Some(1)
        || sources["count"]
            .as_u64()
            .is_none_or(|count| count > receipts)
        || jobs["count"].as_u64() != Some(total)
        || counts.len() != 5
        || total > receipts
    {
        return Err(invalid());
    }
    Ok((
        sources["root"].as_str().ok_or_else(invalid)?,
        jobs["root"].as_str().ok_or_else(invalid)?,
    ))
}

/// Verify a root using the same leaf/branch format as receipt source indexes.
pub fn validate_receipt_index_root(row: &Value, root: &str) -> ResearchResult<()> {
    let invalid =
        || ResearchError::value_error("Research receipt source node is missing or invalid");
    let node = &row["value"];
    let fields = node.as_object().ok_or_else(invalid)?;
    let valid_shape = match node["kind"].as_str() {
        Some("leaf") => {
            fields.len() == 3
                && ["key", "facts"]
                    .into_iter()
                    .all(|field| node[field].as_str().is_some_and(is_hex64))
        }
        Some("branch") => {
            fields.len() == 2
                && node["children"].as_object().is_some_and(|children| {
                    !children.is_empty()
                        && children.iter().all(|(digit, digest)| {
                            digit.len() == 1
                                && digit.bytes().all(|byte| {
                                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                                })
                                && digest.as_str().is_some_and(is_hex64)
                        })
                })
        }
        _ => false,
    };
    if row["version"].as_i64() != Some(1) || !valid_shape || canonical_digest(node) != root {
        return Err(invalid());
    }
    Ok(())
}

// ── Protocol, bindings, receipts, runs, claims, manuscript, visuals ─────────

pub fn normalize_protocol(value: &Value) -> ResearchResult<Value> {
    let empty_map = Map::new();
    let raw = value.as_object().unwrap_or(&empty_map);
    if raw.contains_key("decision_rule") {
        let supplied = raw.get("random_seeds");
        let valid = match supplied {
            None => true,
            Some(Value::Array(arr)) => {
                arr.len() <= 32 && arr.iter().all(|s| as_exact_i64(s).is_some())
            }
            _ => false,
        };
        if !valid {
            return Err(ResearchError::value_error(
                "Scientific random seeds must be an exact integer list of at most 32 entries",
            ));
        }
    }
    let mut seeds = Vec::new();
    if let Some(arr) = raw.get("random_seeds").and_then(Value::as_array) {
        for seed in arr.iter().take(32) {
            if seed.is_boolean() {
                continue;
            }
            if let Some(i) = as_exact_i64(seed) {
                seeds.push(json!(i));
            } else if let Some(f) = seed.as_f64().filter(|f| f.is_finite()) {
                seeds.push(json!(f.trunc() as i64));
            } else if let Some(s) = seed.as_str() {
                if let Ok(i) = s.trim().parse::<i64>() {
                    seeds.push(json!(i));
                }
            }
        }
    }
    let mut stops = Vec::new();
    if let Some(arr) = raw.get("stop_conditions").and_then(Value::as_array) {
        for item in arr.iter().take(16) {
            let t = text_field(Some(item), 1_000);
            if !t.is_empty() {
                stops.push(Value::String(t));
            }
        }
    }
    let mut out = Map::new();
    for key in [
        "primary_metric",
        "baseline",
        "dataset",
        "falsifier",
        "resources",
        "evaluation_protocol",
        "environment",
        "matched_budget",
        "exploratory_plan",
        "validation_plan",
    ] {
        out.insert(
            key.into(),
            Value::String(text_field(raw.get(key), MAX_TEXT)),
        );
    }
    for (k, v) in normalize_portfolio(value) {
        out.insert(k, v);
    }
    out.insert("random_seeds".into(), Value::Array(seeds));
    out.insert("stop_conditions".into(), Value::Array(stops));
    if let Some(dr) = raw.get("decision_rule") {
        out.insert("decision_rule".into(), normalize_decision_rule(dr)?);
    }
    if let Some(ms) = raw.get("measurement_scope") {
        out.insert("measurement_scope".into(), normalize_measurement_scope(ms)?);
    }
    if let Some(of) = raw.get("observation_format") {
        out.insert(
            "observation_format".into(),
            Value::String(normalize_observation_format(of)?),
        );
    }
    Ok(Value::Object(out))
}

pub fn normalize_bindings(value: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    let Some(arr) = value.as_array() else {
        return result;
    };
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for row in arr.iter().take(MAX_BINDINGS) {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let capability = text_field(obj.get("capability"), 120).to_ascii_lowercase();
        let tool = text_field(obj.get("tool"), 240);
        if !re_capability().is_match(&capability) || tool.is_empty() {
            continue;
        }
        if !seen.insert((capability.clone(), tool.clone())) {
            continue;
        }
        let provider = {
            let p = text_field(obj.get("provider"), 120);
            if p.is_empty() {
                "mcp".to_string()
            } else {
                p
            }
        };
        let enabled = match obj.get("enabled") {
            None => true,
            Some(v) => truthy(v),
        };
        let defaults = match obj.get("argument_defaults").and_then(Value::as_object) {
            Some(m) if m.len() <= 48 => Value::Object(m.clone()),
            _ => Value::Object(Map::new()),
        };
        result.push(json!({
            "capability": capability,
            "provider": provider,
            "tool": tool,
            "schema_hash": text_field(obj.get("schema_hash"), 128),
            "enabled": enabled,
            "argument_defaults": defaults,
            "notes": text_field(obj.get("notes"), 2_000),
        }));
    }
    result
}

pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn normalize_tool_receipts(value: &Value) -> ResearchResult<Vec<Value>> {
    if let Some(arr) = value.as_array() {
        if arr.len() > MAX_TOOL_RECEIPTS {
            return Err(ResearchError::value_error(
                "research_tool_receipts_overflow: complete evidence requires paged receipt storage",
            ));
        }
    }
    let mut receipts = Vec::new();
    let Some(arr) = value.as_array() else {
        return Ok(receipts);
    };
    for row in arr.iter().take(MAX_TOOL_RECEIPTS) {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let mut status = text_field(obj.get("status"), 20);
        if !matches!(status.as_str(), "done" | "rejected" | "error" | "pending") {
            status = "error".to_string();
        }
        let mut receipt = Map::new();
        receipt.insert(
            "tool".into(),
            Value::String(text_field(obj.get("tool"), 240)),
        );
        receipt.insert(
            "call_id".into(),
            Value::String(text_field(obj.get("call_id"), 240)),
        );
        receipt.insert("status".into(), Value::String(status));
        receipt.insert(
            "artifact_ref".into(),
            Value::String(text_field(obj.get("artifact_ref"), 1_000)),
        );
        receipt.insert(
            "result_digest".into(),
            Value::String(text_field(obj.get("result_digest"), 128)),
        );
        receipt.insert(
            "result_excerpt".into(),
            Value::String(text_field(obj.get("result_excerpt"), 4_000)),
        );
        receipt.insert(
            "observed_at".into(),
            json!(integer_field(obj.get("observed_at"), 0)),
        );
        if let Some(source) = obj.get("source_task_id") {
            let Some(s) = source.as_str() else {
                return Err(ResearchError::value_error(
                    "Invalid Research receipt source task",
                ));
            };
            if s.is_empty() || s.chars().count() > 160 {
                return Err(ResearchError::value_error(
                    "Invalid Research receipt source task",
                ));
            }
            receipt.insert("source_task_id".into(), Value::String(s.to_string()));
        }
        if let Some(exec_obs) = obj.get("execution_observation") {
            receipt.insert(
                "execution_observation".into(),
                normalize_execution_observation(exec_obs)?,
            );
        }
        if let Some(inc) = obj.get("observation_incomplete") {
            if inc.as_bool() != Some(true) {
                return Err(ResearchError::value_error(
                    "Invalid Research incomplete observation marker",
                ));
            }
            receipt.insert("observation_incomplete".into(), Value::Bool(true));
        }
        if let Some(m) = obj.get("observation_excerpt").and_then(Value::as_str) {
            if m.chars().count() <= 4_000 {
                receipt.insert("observation_excerpt".into(), Value::String(m.to_string()));
            }
        }
        receipts.push(Value::Object(receipt));
    }
    Ok(receipts)
}

pub fn normalize_run_evidence(value: &Value) -> ResearchResult<Vec<Value>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = value.as_array() else {
        return Err(ResearchError::value_error(
            "Research run evidence must be an array",
        ));
    };
    if arr.len() > MAX_RUNS {
        return Err(ResearchError::value_error(format!(
            "Research run evidence exceeds the {MAX_RUNS}-record workspace boundary; no results were truncated"
        )));
    }
    if arr.iter().any(|r| !r.is_object()) {
        return Err(ResearchError::value_error(
            "Research run evidence contains malformed records",
        ));
    }
    let mut result = Vec::with_capacity(arr.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (index, row) in arr.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(ResearchError::value_error(
                "Research run evidence contains malformed records",
            ));
        };
        let mut run_id = text_field(obj.get("id"), 96);
        if run_id.is_empty() {
            run_id = format!("run-{}", index + 1);
        }
        if !seen.insert(run_id.clone()) {
            return Err(ResearchError::value_error(
                "Research run evidence contains duplicate run identities",
            ));
        }
        let mut status = text_field(obj.get("status"), 24);
        if !matches!(
            status.as_str(),
            "planned" | "running" | "passed" | "failed" | "inconclusive"
        ) {
            status = "planned".to_string();
        }
        let mut artifact_refs: Vec<String> = Vec::new();
        if let Some(a) = obj.get("artifact_refs").and_then(Value::as_array) {
            for item in a.iter().take(32) {
                let t = text_field(Some(item), 1_000);
                if !t.is_empty() {
                    artifact_refs.push(t);
                }
            }
        }
        let artifact_ref = text_field(obj.get("artifact_ref"), 1_000);
        if !artifact_ref.is_empty() && !artifact_refs.contains(&artifact_ref) {
            artifact_refs.insert(0, artifact_ref.clone());
        }
        let exec_status = match obj.get("execution_status").and_then(Value::as_str) {
            Some(s @ ("planned" | "queued" | "running" | "completed" | "failed")) => s.to_string(),
            _ => match status.as_str() {
                "passed" | "inconclusive" => "completed".to_string(),
                "failed" => "failed".to_string(),
                other => other.to_string(),
            },
        };
        let sci_outcome = match obj.get("scientific_outcome").and_then(Value::as_str) {
            Some(s @ ("supported" | "refuted" | "inconclusive")) => s.to_string(),
            _ => "inconclusive".to_string(),
        };
        let tool_receipts =
            normalize_tool_receipts(obj.get("tool_receipts").unwrap_or(&Value::Null))?;
        let mut rec = Map::new();
        rec.insert("id".into(), Value::String(run_id));
        rec.insert(
            "label".into(),
            Value::String(text_field(obj.get("label"), 240)),
        );
        rec.insert("status".into(), Value::String(status));
        rec.insert(
            "metric".into(),
            Value::String(text_field(obj.get("metric"), 500)),
        );
        rec.insert(
            "baseline".into(),
            Value::String(text_field(obj.get("baseline"), 500)),
        );
        rec.insert(
            "delta".into(),
            Value::String(text_field(obj.get("delta"), 500)),
        );
        rec.insert("artifact_ref".into(), Value::String(artifact_ref));
        rec.insert(
            "artifact_refs".into(),
            Value::Array(artifact_refs.into_iter().map(Value::String).collect()),
        );
        rec.insert(
            "backend".into(),
            Value::String(text_field(obj.get("backend"), 240)),
        );
        rec.insert(
            "remote_job_id".into(),
            Value::String(text_field(obj.get("remote_job_id"), 500)),
        );
        rec.insert(
            "spec_digest".into(),
            Value::String(text_field(obj.get("spec_digest"), 128)),
        );
        rec.insert(
            "protocol_digest".into(),
            Value::String(text_field(obj.get("protocol_digest"), 64)),
        );
        rec.insert(
            "hypothesis_digest".into(),
            Value::String(text_field(obj.get("hypothesis_digest"), 64)),
        );
        rec.insert("execution_status".into(), Value::String(exec_status));
        rec.insert("scientific_outcome".into(), Value::String(sci_outcome));
        rec.insert(
            "task_id".into(),
            Value::String(text_field(obj.get("task_id"), 160)),
        );
        rec.insert(
            "notes".into(),
            Value::String(text_field(obj.get("notes"), MAX_TEXT)),
        );
        rec.insert("tool_receipts".into(), Value::Array(tool_receipts));
        rec.insert(
            "started_at".into(),
            json!(integer_field(obj.get("started_at"), 0)),
        );
        rec.insert(
            "finished_at".into(),
            json!(integer_field(obj.get("finished_at"), 0)),
        );
        rec.insert(
            "updated_at".into(),
            json!(integer_field(obj.get("updated_at"), 0)),
        );
        if let Some(ptr) = obj.get("receipt_progress") {
            let Some(s) = ptr.as_str() else {
                return Err(ResearchError::value_error(
                    "Invalid Research receipt progress pointer",
                ));
            };
            if !is_hex64(s) {
                return Err(ResearchError::value_error(
                    "Invalid Research receipt progress pointer",
                ));
            }
            rec.insert("receipt_progress".into(), Value::String(s.to_string()));
        }
        if let Some(ev) = obj.get("receipt_evidence") {
            rec.insert("receipt_evidence".into(), normalize_receipt_evidence(ev)?);
        }
        if let Some(hist) = obj.get("receipt_history") {
            rec.insert(
                "receipt_history".into(),
                normalize_receipt_page_reference(hist)?,
            );
        }
        result.push(Value::Object(rec));
    }
    Ok(result)
}

pub fn run_result_identity(run: &Value) -> ResearchResult<String> {
    let rows = normalize_run_evidence(&Value::Array(vec![run.clone()]))?;
    let row = rows
        .first()
        .and_then(Value::as_object)
        .ok_or_else(|| ResearchError::value_error("Normalized run evidence must be an object"))?;
    let mut evidence = Map::new();
    for key in [
        "task_id",
        "protocol_digest",
        "hypothesis_digest",
        "execution_status",
        "scientific_outcome",
        "artifact_refs",
        "artifact_ref",
        "remote_job_id",
        "backend",
    ] {
        evidence.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
    }
    let receipts: Vec<Value> = row
        .get("tool_receipts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    let mut m = r.as_object().cloned().unwrap_or_default();
                    m.remove("observed_at");
                    Value::Object(m)
                })
                .collect()
        })
        .unwrap_or_default();
    evidence.insert("tool_receipts".into(), Value::Array(receipts));
    Ok(canonical_digest(&Value::Object(evidence)))
}

pub fn normalize_claims(value: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    let Some(arr) = value.as_array() else {
        return result;
    };
    for (index, row) in arr.iter().take(MAX_CLAIMS).enumerate() {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let mut status = text_field(obj.get("status"), 24);
        if !matches!(
            status.as_str(),
            "draft" | "supported" | "contested" | "rejected"
        ) {
            status = "draft".to_string();
        }
        let mut refs = Vec::new();
        if let Some(a) = obj.get("evidence_refs").and_then(Value::as_array) {
            for item in a.iter().take(24) {
                let t = text_field(Some(item), 1_000);
                if !t.is_empty() {
                    refs.push(Value::String(t));
                }
            }
        }
        if status == "supported" && refs.is_empty() {
            status = "draft".to_string();
        }
        let mut id = text_field(obj.get("id"), 96);
        if id.is_empty() {
            id = format!("claim-{}", index + 1);
        }
        let mut out = Map::new();
        out.insert("id".into(), Value::String(id));
        out.insert(
            "text".into(),
            Value::String(text_field(obj.get("text"), MAX_TEXT)),
        );
        if let Some(scope @ ("supported" | "refuted" | "inconclusive")) =
            obj.get("outcome_scope").and_then(Value::as_str)
        {
            out.insert("outcome_scope".into(), Value::String(scope.to_string()));
        }
        out.insert("status".into(), Value::String(status));
        out.insert("evidence_refs".into(), Value::Array(refs));
        out.insert(
            "protocol_digest".into(),
            Value::String(text_field(obj.get("protocol_digest"), 64)),
        );
        out.insert(
            "hypothesis_digest".into(),
            Value::String(text_field(obj.get("hypothesis_digest"), 64)),
        );
        out.insert(
            "evidence_digest".into(),
            Value::String(text_field(obj.get("evidence_digest"), 64)),
        );
        result.push(Value::Object(out));
    }
    result
}

pub fn normalize_manuscript(value: &Value) -> Value {
    let empty_map = Map::new();
    let raw = value.as_object().unwrap_or(&empty_map);
    let mut out = Map::new();
    for key in [
        "title",
        "venue",
        "abstract",
        "keywords",
        "method",
        "results",
        "limitations",
        "introduction",
        "related_work",
        "experiments",
        "conclusion",
        "ethics",
    ] {
        out.insert(
            key.into(),
            Value::String(text_field(raw.get(key), MAX_TEXT)),
        );
    }
    out.insert(
        "scientific_dependency_digest".into(),
        Value::String(text_field(raw.get("scientific_dependency_digest"), 64)),
    );
    Value::Object(out)
}

pub fn normalize_source_files(value: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    let Some(arr) = value.as_array() else {
        return result;
    };
    let mut seen = HashSet::new();
    for row in arr {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let path = normalize_source_path(obj.get("path").unwrap_or(&Value::Null));
        if path.is_empty() || !seen.insert(path.clone()) {
            continue;
        }
        let content = obj
            .get("content")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        let digest = sha256_hex(content.as_bytes());
        result.push(json!({
            "path": path,
            "content": content,
            "sha256": digest,
            "updated_at": integer_field(obj.get("updated_at"), 0),
        }));
    }
    result
}

pub fn normalize_visuals(value: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    let Some(arr) = value.as_array() else {
        return result;
    };
    for (index, row) in arr.iter().take(MAX_VISUALS).enumerate() {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let mut status = text_field(obj.get("status"), 24);
        if !matches!(
            status.as_str(),
            "planned" | "generated" | "verified" | "rejected"
        ) {
            status = "planned".to_string();
        }
        let mut id = text_field(obj.get("id"), 96);
        if id.is_empty() {
            id = format!("visual-{}", index + 1);
        }
        result.push(json!({
            "id": id,
            "title": text_field(obj.get("title"), 500),
            "caption": text_field(obj.get("caption"), 4_000),
            "data_ref": text_field(obj.get("data_ref"), 1_000),
            "script_ref": text_field(obj.get("script_ref"), 1_000),
            "output_ref": text_field(obj.get("output_ref"), 1_000),
            "status": status,
        }));
    }
    result
}

pub fn default_program_fields() -> Value {
    let empty_proto = normalize_protocol(&json!({})).unwrap_or_else(|_| Value::Object(Map::new()));
    json!({
        "protocol": empty_proto,
        "capability_bindings": [],
        "runs": [],
        "claims": [],
        "decision": research_decision(&json!({}), &[], None),
        "manuscript_audit": manuscript_audit(&[], &[], None, None),
        "manuscript": normalize_manuscript(&json!({})),
        "source_files": [],
        "figures": [],
        "tables": [],
        "compilation": {
            "mode": "unconfigured",
            "status": "not_run",
            "detail": "",
            "source_digest": "",
            "engine": "",
            "compiled_at": 0,
            "build": null,
        },
        "publication": {
            "provider": "",
            "status": "not_started",
            "project_ref": "",
            "project_url": "",
            "source_digest": "",
            "published_at": 0,
            "detail": "",
        },
    })
}

pub struct DependencyDigests {
    pub protocol_digest: String,
    pub hypothesis_digest: String,
}

pub fn hypothesis_identity_payload(program: &Value) -> Value {
    let empty_map = Map::new();
    let obj = program.as_object().unwrap_or(&empty_map);
    let hypothesis = text_field(obj.get("hypothesis"), MAX_TEXT);
    let src = obj.get("selected_idea_source_task_id");
    if src.map(truthy).unwrap_or(false) {
        let idea_id = obj
            .get("selected_idea_id")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        return json!({
            "hypothesis": hypothesis,
            "idea_id": idea_id,
            "source_task_id": src.cloned().unwrap_or(Value::Null),
        });
    }
    Value::String(hypothesis)
}

pub fn dependency_digests(program: &Value) -> ResearchResult<DependencyDigests> {
    let proto_raw = program.get("protocol").unwrap_or(&Value::Null);
    let norm_proto = normalize_protocol(proto_raw)?;
    let hyp_payload = hypothesis_identity_payload(program);
    Ok(DependencyDigests {
        protocol_digest: canonical_digest(&norm_proto),
        hypothesis_digest: canonical_digest(&hyp_payload),
    })
}

pub fn claim_evidence_digest(claim: &Value, runs: &[Value]) -> String {
    let refs: HashSet<String> = claim
        .get("evidence_refs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut linked = Vec::new();
    for row in runs {
        let mut row_ids: Vec<&str> = Vec::new();
        for k in ["id", "task_id", "artifact_ref"] {
            if let Some(s) = row.get(k).and_then(Value::as_str) {
                row_ids.push(s);
            }
        }
        if let Some(arr) = row.get("artifact_refs").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    row_ids.push(s);
                }
            }
        }
        if row_ids.iter().any(|id| refs.contains(*id)) {
            linked.push(row.clone());
        }
    }
    let mut sorted_refs: Vec<String> = refs.into_iter().collect();
    sorted_refs.sort();
    canonical_digest(&json!({
        "text": claim.get("text").cloned().unwrap_or(Value::Null),
        "refs": sorted_refs,
        "runs": linked,
    }))
}

// ── History pure domain (ports `packages/tofu-research/src/research`) ───────────────────

pub fn scope_digest(program: &Value) -> ResearchResult<String> {
    let deps = dependency_digests(program)?;
    Ok(canonical_digest(&json!({
        "protocol_digest": deps.protocol_digest,
        "hypothesis_digest": deps.hypothesis_digest,
    })))
}

pub fn empty_history(program: &Value) -> ResearchResult<Value> {
    let mut outcomes = Map::new();
    for o in OUTCOMES {
        outcomes.insert(o.into(), json!(0));
    }
    let mut audit_failures = Map::new();
    for c in AUDIT_CHECKS {
        audit_failures.insert(c.into(), json!(0));
    }
    Ok(json!({
        "source_index": empty_source_index_reference(1),
        "head": "",
        "count": 0,
        "scope": scope_digest(program)?,
        "audit_version": OBSERVATION_AUDIT_VERSION,
        "outcomes": Value::Object(outcomes),
        "evidence_sum": "0".repeat(64),
        "audit_failures": Value::Object(audit_failures),
        "artifact_count": 0,
    }))
}

/// Validate a retained archive page before following or exposing its lineage.
/// The caller supplies the exact hash/count from the committed workspace head.
pub fn validate_observation_page<'a>(
    row: &'a Value,
    head: &str,
    count: u64,
) -> ResearchResult<&'a Value> {
    // Historical archive format: at most sixteen canonical completed runs.
    const PAGE_RUNS: usize = 16;
    let invalid = || ResearchError::value_error("Research history page is missing or invalid");
    let value = &row["value"];
    let page = value.as_object().ok_or_else(invalid)?;
    let previous = page
        .get("previous")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let previous_count = page
        .get("previous_count")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)?;
    let runs = page
        .get("runs")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if row["version"].as_i64() != Some(1)
        || !is_hex64(head)
        || count == 0
        || page.len() != 4
        || page.get("count").and_then(Value::as_u64) != Some(count)
        || !(1..=PAGE_RUNS).contains(&runs.len())
        || count.checked_sub(previous_count) != Some(runs.len() as u64)
        || previous.is_empty() != (previous_count == 0)
        || (!previous.is_empty() && !is_hex64(previous))
    {
        return Err(invalid());
    }
    let encoded = crate::json_util::canonical_json_sorted(value);
    if encoded.len() > MAX_PROGRAM_BYTES || crate::json_util::sha256_hex(encoded.as_bytes()) != head
    {
        return Err(invalid());
    }
    if normalize_run_evidence(&page["runs"])? != *runs
        || runs
            .iter()
            .any(|run| run["execution_status"] != "completed")
    {
        return Err(invalid());
    }
    Ok(value)
}

pub fn normalize_history(value: &Value) -> ResearchResult<Value> {
    let Some(obj) = value.as_object() else {
        return Err(ResearchError::value_error(
            "Invalid research history descriptor",
        ));
    };
    let mut result = obj.clone();
    if !result.contains_key("audit_version") {
        result.insert("audit_version".into(), json!(0));
    }
    let src_idx_raw = result
        .get("source_index")
        .cloned()
        .unwrap_or_else(|| empty_source_index_reference(0));
    result.insert(
        "source_index".into(),
        normalize_source_index_reference(&src_idx_raw)?,
    );
    let expected_keys: HashSet<&str> = [
        "head",
        "count",
        "scope",
        "outcomes",
        "evidence_sum",
        "audit_failures",
        "artifact_count",
        "audit_version",
        "source_index",
    ]
    .into_iter()
    .collect();
    let keys: HashSet<&str> = result.keys().map(String::as_str).collect();
    if keys != expected_keys {
        return Err(ResearchError::value_error(
            "Invalid research history descriptor",
        ));
    }
    let audit_ver = as_exact_i64(&result["audit_version"])
        .ok_or_else(|| ResearchError::value_error("Invalid research history descriptor"))?;
    if !(0..=OBSERVATION_AUDIT_VERSION).contains(&audit_ver) {
        return Err(ResearchError::value_error(
            "Invalid research history descriptor",
        ));
    }
    let count = as_exact_i64(&result["count"])
        .ok_or_else(|| ResearchError::value_error("Invalid research history descriptor"))?;
    let artifact_count = as_exact_i64(&result["artifact_count"])
        .ok_or_else(|| ResearchError::value_error("Invalid research history descriptor"))?;
    let head = result["head"]
        .as_str()
        .ok_or_else(|| ResearchError::value_error("Invalid research history descriptor"))?;
    let scope = result["scope"]
        .as_str()
        .ok_or_else(|| ResearchError::value_error("Invalid research history descriptor"))?;
    let evidence_sum = result["evidence_sum"]
        .as_str()
        .ok_or_else(|| ResearchError::value_error("Invalid research history descriptor"))?;
    if count < 0
        || artifact_count < 0
        || (!head.is_empty() && !is_hex64(head))
        || (!head.is_empty()) != (count > 0)
        || !is_hex64(scope)
        || !is_hex64(evidence_sum)
    {
        return Err(ResearchError::value_error(
            "Invalid research history descriptor",
        ));
    }

    let outcomes = result["outcomes"]
        .as_object()
        .ok_or_else(|| ResearchError::value_error("Invalid research history aggregate"))?;
    if outcomes.len() != OUTCOMES.len()
        || !OUTCOMES.iter().all(|k| {
            outcomes
                .get(*k)
                .and_then(as_exact_i64)
                .map(|v| v >= 0)
                .unwrap_or(false)
        })
    {
        return Err(ResearchError::value_error(
            "Invalid research history aggregate",
        ));
    }
    let audit_failures = result["audit_failures"]
        .as_object()
        .ok_or_else(|| ResearchError::value_error("Invalid research history aggregate"))?;
    if audit_failures.len() != AUDIT_CHECKS.len()
        || !AUDIT_CHECKS.iter().all(|k| {
            audit_failures
                .get(*k)
                .and_then(as_exact_i64)
                .map(|v| v >= 0)
                .unwrap_or(false)
        })
    {
        return Err(ResearchError::value_error(
            "Invalid research history aggregate",
        ));
    }
    let eligible: i64 = outcomes.values().filter_map(as_exact_i64).sum();
    if eligible > count
        || artifact_count > eligible
        || (eligible == 0 && evidence_sum != "0".repeat(64))
        || audit_failures
            .values()
            .filter_map(as_exact_i64)
            .any(|v| v > eligible)
    {
        return Err(ResearchError::value_error(
            "Invalid research history aggregate",
        ));
    }
    Ok(Value::Object(result))
}

pub fn summary_for_program(program: &Value) -> ResearchResult<Value> {
    let val = program.get("history").unwrap_or(&Value::Null);
    if val.is_null() {
        return empty_history(program);
    }
    let mut history = normalize_history(val)?;
    if history.get("scope").and_then(Value::as_str) != Some(scope_digest(program)?.as_str()) {
        return empty_history(program);
    }
    if history.get("audit_version").and_then(as_exact_i64) != Some(OBSERVATION_AUDIT_VERSION) {
        let eligible: i64 = history
            .get("outcomes")
            .and_then(Value::as_object)
            .map(|m| m.values().filter_map(as_exact_i64).sum())
            .unwrap_or(0);
        let mut af = Map::new();
        for c in AUDIT_CHECKS {
            af.insert(c.into(), json!(eligible));
        }
        let mut oc = Map::new();
        for o in OUTCOMES {
            oc.insert(
                o.into(),
                json!(if o == "inconclusive" { eligible } else { 0 }),
            );
        }
        history["audit_failures"] = Value::Object(af);
        history["outcomes"] = Value::Object(oc);
    }
    Ok(history)
}

pub fn observation_commitment_hex(run: &Value) -> ResearchResult<String> {
    let norm = normalize_run_evidence(&Value::Array(vec![run.clone()]))?;
    Ok(canonical_digest(&norm[0]))
}

pub fn aggregate_observation(
    history: &mut Value,
    run: &Value,
    program: &Value,
) -> ResearchResult<()> {
    let deps = dependency_digests(program)?;
    if run.get("protocol_digest").and_then(Value::as_str) != Some(deps.protocol_digest.as_str())
        || run.get("hypothesis_digest").and_then(Value::as_str)
            != Some(deps.hypothesis_digest.as_str())
    {
        return Ok(());
    }
    let mut current_obj = run.as_object().cloned().unwrap_or_default();
    current_obj.insert("validity".into(), Value::String("current".into()));
    let current = Value::Object(current_obj);
    if !authoritative(&current) {
        return Ok(());
    }
    let proto = program.get("protocol");
    let eff = effective_outcome(&current, proto);
    if let Some(oc) = history.get_mut("outcomes").and_then(Value::as_object_mut) {
        let prev = oc.get(&eff).and_then(Value::as_i64).unwrap_or(0);
        oc.insert(eff, json!(prev + 1));
    }
    let prev_sum = history
        .get("evidence_sum")
        .and_then(Value::as_str)
        .unwrap_or(&"0".repeat(64))
        .to_string();
    let comm = observation_commitment_hex(run)?;
    history["evidence_sum"] = Value::String(add_hex256_mod(&prev_sum, &comm)?);
    let has_art = !run
        .get("artifact_ref")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
        || run
            .get("artifact_refs")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false);
    if has_art {
        let prev_ac = history
            .get("artifact_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        history["artifact_count"] = json!(prev_ac + 1);
    }
    let audit = manuscript_audit(&[current], &[], None, proto);
    if let Some(checks) = audit.get("checks").and_then(Value::as_array) {
        if let Some(af) = history
            .get_mut("audit_failures")
            .and_then(Value::as_object_mut)
        {
            for ck in checks {
                let id = ck.get("id").and_then(Value::as_str).unwrap_or("");
                let ok = ck.get("ok").and_then(Value::as_bool).unwrap_or(false);
                if AUDIT_CHECKS.contains(&id) && !ok {
                    let prev = af.get(id).and_then(Value::as_i64).unwrap_or(0);
                    af.insert(id.to_string(), json!(prev + 1));
                }
            }
        }
    }
    Ok(())
}

// ── Program validation, readiness, compaction ───────────────────────────────

pub fn validated_evidence(raw: &Value) -> ResearchResult<(Vec<Value>, Vec<Value>)> {
    let deps = dependency_digests(raw)?;
    let mut runs = normalize_run_evidence(raw.get("runs").unwrap_or(&Value::Null))?;
    for run in &mut runs {
        let Some(obj) = run.as_object_mut() else {
            continue;
        };
        let pd = obj
            .get("protocol_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        let hd = obj
            .get("hypothesis_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        let validity = if pd.is_empty() || hd.is_empty() {
            "unverified"
        } else if pd == deps.protocol_digest && hd == deps.hypothesis_digest {
            "current"
        } else {
            "stale"
        };
        obj.insert("validity".into(), Value::String(validity.to_string()));
    }
    let history = summary_for_program(raw)?;
    let proto = raw.get("protocol");
    let unresolved = has_unresolved_evidence(&runs, Some(&history), proto);
    let mut claims = normalize_claims(raw.get("claims").unwrap_or(&Value::Null));

    let mut supported_refs_by_outcome: HashMap<String, HashSet<String>> = HashMap::new();
    if !claims.is_empty() {
        for run in &runs {
            if authoritative(run) && receipt_outcome_consistent(run, proto) {
                let oc = run
                    .get("scientific_outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("inconclusive")
                    .to_string();
                let set = supported_refs_by_outcome.entry(oc).or_default();
                for k in ["id", "task_id", "artifact_ref"] {
                    if let Some(s) = run.get(k).and_then(Value::as_str) {
                        set.insert(s.to_string());
                    }
                }
                if let Some(arr) = run.get("artifact_refs").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            set.insert(s.to_string());
                        }
                    }
                }
            }
        }
    }

    for claim in &mut claims {
        let c_ev_dig = claim_evidence_digest(claim, &runs);
        let Some(cobj) = claim.as_object_mut() else {
            continue;
        };
        let refs: HashSet<String> = cobj
            .get("evidence_refs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let scope = cobj
            .get("outcome_scope")
            .and_then(Value::as_str)
            .unwrap_or("supported");
        let empty_set = HashSet::new();
        let supported_refs = supported_refs_by_outcome.get(scope).unwrap_or(&empty_set);
        let c_pd = cobj
            .get("protocol_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        let c_hd = cobj
            .get("hypothesis_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        let c_ed = cobj
            .get("evidence_digest")
            .and_then(Value::as_str)
            .unwrap_or("");
        let missing = c_pd.is_empty() || c_hd.is_empty() || c_ed.is_empty();
        let current = !missing
            && !unresolved
            && c_pd == deps.protocol_digest
            && c_hd == deps.hypothesis_digest
            && c_ed == c_ev_dig
            && !refs.is_empty()
            && refs.is_subset(supported_refs);
        let validity = if current {
            "current"
        } else if missing {
            "unverified"
        } else {
            "stale"
        };
        let reason = if current {
            ""
        } else if unresolved {
            "Current protocol has conflicting or inconclusive evidence; resolve the tested scope"
        } else if missing {
            "Missing dependency snapshot or verified support"
        } else {
            "Protocol, hypothesis, or supporting evidence changed or is not supportive"
        };
        cobj.insert("validity".into(), Value::String(validity.to_string()));
        cobj.insert("validity_reason".into(), Value::String(reason.to_string()));
        if cobj.get("status").and_then(Value::as_str) == Some("supported") && !current {
            cobj.insert("status".into(), Value::String("contested".to_string()));
        }
    }
    Ok((runs, claims))
}

pub fn scientific_dependency_digest(program: &Value) -> ResearchResult<String> {
    let (runs, claims) = validated_evidence(program)?;
    let deps = dependency_digests(program)?;
    let mut claims_out = Vec::with_capacity(claims.len());
    for claim in &claims {
        let mut cobj = claim.as_object().cloned().unwrap_or_default();
        cobj.insert(
            "current_evidence_digest".into(),
            Value::String(claim_evidence_digest(claim, &runs)),
        );
        claims_out.push(Value::Object(cobj));
    }
    let mut reviewed = Map::new();
    reviewed.insert(
        "observation_audit_version".into(),
        json!(OBSERVATION_AUDIT_VERSION),
    );
    reviewed.insert(
        "protocol_digest".into(),
        Value::String(deps.protocol_digest),
    );
    reviewed.insert(
        "hypothesis_digest".into(),
        Value::String(deps.hypothesis_digest),
    );
    reviewed.insert("claims".into(), Value::Array(claims_out));

    let history = summary_for_program(program)?;
    if has_unresolved_evidence(&runs, Some(&history), program.get("protocol")) {
        let eligible: Vec<&Value> = runs.iter().filter(|r| authoritative(r)).collect();
        let hist_count: i64 = history
            .get("outcomes")
            .and_then(Value::as_object)
            .map(|m| m.values().filter_map(as_exact_i64).sum())
            .unwrap_or(0);
        let mut acc = history["evidence_sum"]
            .as_str()
            .unwrap_or(&"0".repeat(64))
            .to_string();
        for run in &eligible {
            let comm = observation_commitment_hex(run)?;
            acc = add_hex256_mod(&acc, &comm)?;
        }
        reviewed.insert(
            "unresolved_evidence".into(),
            json!({
                "count": (eligible.len() as i64) + hist_count,
                "sum": acc,
            }),
        );
    }
    Ok(canonical_digest(&Value::Object(reviewed)))
}

pub fn normalized_compiled_build(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return Value::Null;
    };
    let widths: [(&str, usize, usize); 5] = [
        ("document_id", 32, 64),
        ("build_id", 32, 32),
        ("source_digest", 64, 64),
        ("manifest_digest", 64, 64),
        ("pdf_sha256", 64, 64),
    ];
    let mut result = Map::new();
    for (key, min_len, max_len) in widths {
        let Some(s) = obj.get(key).and_then(Value::as_str) else {
            return Value::Null;
        };
        if !(min_len..=max_len).contains(&s.len())
            || !s
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Value::Null;
        }
        result.insert(key.into(), Value::String(s.to_string()));
    }
    Value::Object(result)
}

pub fn compilation_current(compilation: &Value, source_digest: &str) -> bool {
    let Some(obj) = compilation.as_object() else {
        return false;
    };
    let build = normalized_compiled_build(obj.get("build").unwrap_or(&Value::Null));
    obj.get("mode").and_then(Value::as_str) == Some("paper_build")
        && obj.get("status").and_then(Value::as_str) == Some("passing")
        && obj.get("source_digest").and_then(Value::as_str) == Some(source_digest)
        && build.is_object()
        && build.get("source_digest").and_then(Value::as_str) == Some(source_digest)
}

pub fn normalize_program_fields(raw: &Value) -> ResearchResult<Value> {
    let empty_map = Map::new();
    let raw_obj = raw.as_object().unwrap_or(&empty_map);
    let comp = raw_obj
        .get("compilation")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let comp_val = Value::Object(comp.clone());
    let compile_mode = text_field(comp.get("mode"), 40);
    let mut compile_status = text_field(comp.get("status"), 40);
    let pub_obj = raw_obj
        .get("publication")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let publish_status = text_field(pub_obj.get("status"), 40);

    let source_files = normalize_source_files(raw_obj.get("source_files").unwrap_or(&Value::Null));
    let (runs, claims) = validated_evidence(raw)?;
    let compiled_digest = text_field(comp.get("source_digest"), 128);
    let current_digest = source_tree_digest(&Value::Array(source_files.clone()));
    if compile_status == "passing" && !compilation_current(&comp_val, &current_digest) {
        compile_status = "not_run".to_string();
    }
    let norm_proto = normalize_protocol(raw_obj.get("protocol").unwrap_or(&Value::Null))?;
    let hist_summary = summary_for_program(raw)?;

    let mut out = Map::new();
    out.insert("protocol".into(), norm_proto.clone());
    out.insert(
        "capability_bindings".into(),
        Value::Array(normalize_bindings(
            raw_obj.get("capability_bindings").unwrap_or(&Value::Null),
        )),
    );
    out.insert("runs".into(), Value::Array(runs.clone()));
    out.insert("claims".into(), Value::Array(claims.clone()));
    if let Some(h) = raw_obj.get("history") {
        if !h.is_null() {
            out.insert("history".into(), normalize_history(h)?);
        }
    }
    out.insert(
        "decision".into(),
        research_decision(&norm_proto, &runs, Some(&hist_summary)),
    );
    out.insert(
        "manuscript_audit".into(),
        manuscript_audit(&runs, &claims, Some(&hist_summary), raw_obj.get("protocol")),
    );
    out.insert(
        "manuscript".into(),
        normalize_manuscript(raw_obj.get("manuscript").unwrap_or(&Value::Null)),
    );
    out.insert("source_files".into(), Value::Array(source_files));
    out.insert(
        "figures".into(),
        Value::Array(normalize_visuals(
            raw_obj.get("figures").unwrap_or(&Value::Null),
        )),
    );
    out.insert(
        "tables".into(),
        Value::Array(normalize_visuals(
            raw_obj.get("tables").unwrap_or(&Value::Null),
        )),
    );
    out.insert(
        "compilation".into(),
        json!({
            "mode": if compile_mode == "paper_build" { "paper_build" } else { "unconfigured" },
            "status": if matches!(compile_status.as_str(), "not_run" | "passing" | "failing") {
                compile_status.as_str()
            } else {
                "not_run"
            },
            "detail": text_field(comp.get("detail"), 4_000),
            "source_digest": compiled_digest,
            "engine": text_field(comp.get("engine"), 240),
            "compiled_at": integer_field(comp.get("compiled_at"), 0),
            "build": normalized_compiled_build(comp.get("build").unwrap_or(&Value::Null)),
        }),
    );
    out.insert(
        "publication".into(),
        json!({
            "provider": text_field(pub_obj.get("provider"), 120),
            "status": if matches!(
                publish_status.as_str(),
                "not_started" | "syncing" | "published" | "conflict" | "failed"
            ) {
                publish_status.as_str()
            } else {
                "not_started"
            },
            "project_ref": text_field(pub_obj.get("project_ref"), 1_000),
            "project_url": public_http_url(pub_obj.get("project_url")),
            "source_digest": text_field(pub_obj.get("source_digest"), 128),
            "published_at": integer_field(pub_obj.get("published_at"), 0),
            "detail": text_field(pub_obj.get("detail"), 4_000),
        }),
    );
    Ok(Value::Object(out))
}

pub fn readiness(program: &Value) -> ResearchResult<Value> {
    let empty_map = Map::new();
    let pobj = program.as_object().unwrap_or(&empty_map);
    let protocol = pobj
        .get("protocol")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let protocol_val = Value::Object(protocol.clone());
    let manuscript = pobj
        .get("manuscript")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let (runs, claims) = validated_evidence(program)?;
    let source_files = pobj
        .get("source_files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let digest = source_tree_digest(&Value::Array(source_files.clone()));
    let sci_dep_digest = scientific_dependency_digest(program)?;
    let manuscript_current = manuscript
        .get("scientific_dependency_digest")
        .and_then(Value::as_str)
        == Some(sci_dep_digest.as_str());
    let comp_val = pobj
        .get("compilation")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let pub_val = pobj
        .get("publication")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let hist = summary_for_program(program)?;

    let protocol_ok = ["primary_metric", "baseline", "dataset", "falsifier"]
        .iter()
        .all(|k| !text_field(protocol.get(*k), MAX_TEXT).is_empty());
    let run_evidence_ok = hist
        .get("artifact_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        > 0
        || runs.iter().any(|row| {
            row.get("execution_status").and_then(Value::as_str) == Some("completed")
                && matches!(
                    row.get("scientific_outcome").and_then(Value::as_str),
                    Some("supported" | "refuted" | "inconclusive")
                )
                && row.get("validity").and_then(Value::as_str) == Some("current")
                && row
                    .get("tool_receipts")
                    .and_then(Value::as_array)
                    .map(|tr| {
                        tr.iter().any(|r| {
                            r.get("status").and_then(Value::as_str) == Some("done")
                                && !r
                                    .get("result_digest")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .is_empty()
                        })
                    })
                    .unwrap_or(false)
                && (!row
                    .get("artifact_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                    || row
                        .get("artifact_refs")
                        .and_then(Value::as_array)
                        .map(|a| !a.is_empty())
                        .unwrap_or(false))
        });
    let claims_ok = !claims.is_empty()
        && claims.iter().all(|row| {
            row.get("status").and_then(Value::as_str) == Some("supported")
                && row
                    .get("evidence_refs")
                    .and_then(Value::as_array)
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
        });
    let manuscript_ok = ["title", "abstract", "method", "results", "limitations"]
        .iter()
        .all(|k| !text_field(manuscript.get(*k), MAX_TEXT).is_empty())
        && !source_files.is_empty()
        && manuscript_current;
    let compile_ok = !source_files.is_empty() && compilation_current(&comp_val, &digest);

    let mut gates = vec![
        json!({"id": "protocol", "ok": protocol_ok}),
        json!({"id": "run_evidence", "ok": run_evidence_ok}),
        json!({"id": "claims", "ok": claims_ok}),
        json!({"id": "manuscript", "ok": manuscript_ok}),
        json!({"id": "compile", "ok": compile_ok}),
    ];
    let audit = manuscript_audit(&runs, &claims, Some(&hist), pobj.get("protocol"));
    if let Some(checks) = audit.get("checks").and_then(Value::as_array) {
        gates.extend(checks.iter().cloned());
    }
    let ready = gates
        .iter()
        .all(|g| g.get("ok").and_then(Value::as_bool) == Some(true));
    let published_current = !source_files.is_empty()
        && manuscript_current
        && pub_val.get("status").and_then(Value::as_str) == Some("published")
        && !digest.is_empty()
        && pub_val.get("source_digest").and_then(Value::as_str) == Some(digest.as_str());

    Ok(json!({
        "ready": ready,
        "decision": research_decision(&protocol_val, &runs, Some(&hist)),
        "manuscript_audit": audit,
        "gates": gates,
        "source_digest": digest,
        "published_current": published_current,
    }))
}

pub fn encoded_program_size(program: &Value) -> usize {
    canonical_json_unsorted(program).len()
}

pub fn compact_observations(program: &Value) -> ResearchResult<(Vec<Value>, Vec<Value>)> {
    let runs = normalize_run_evidence(program.get("runs").unwrap_or(&Value::Null))?;
    let pressured = |rows: &[Value]| -> ResearchResult<bool> {
        let mut proposal = program.as_object().cloned().unwrap_or_default();
        proposal.insert("runs".into(), Value::Array(rows.to_vec()));
        proposal.insert("source_files".into(), Value::Array(Vec::new()));
        let prop_val = Value::Object(proposal.clone());
        let norm = normalize_program_fields(&prop_val)?;
        if let Some(nobj) = norm.as_object() {
            for (k, v) in nobj {
                proposal.insert(k.clone(), v.clone());
            }
        }
        let encoded_len = canonical_json_sorted(&Value::Object(proposal)).len();
        Ok(encoded_len > MAX_PROGRAM_BYTES - 4096)
    };

    if runs.len() < ROLLOVER_RUNS && !pressured(&runs)? {
        return Ok((runs, Vec::new()));
    }
    let mut refs: HashSet<String> = HashSet::new();
    if let Some(claims) = program.get("claims").and_then(Value::as_array) {
        for claim in claims {
            if let Some(er) = claim.get("evidence_refs").and_then(Value::as_array) {
                for r in er {
                    if let Some(s) = r.as_str() {
                        refs.insert(s.to_string());
                    }
                }
            }
        }
    }
    let mut retained = runs.clone();
    let mut archived = Vec::new();
    for run in &runs {
        if retained.len() <= WORKING_RUNS && !pressured(&retained)? {
            break;
        }
        let mut identities: HashSet<String> = HashSet::new();
        for k in ["id", "task_id", "artifact_ref"] {
            if let Some(s) = run.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                identities.insert(s.to_string());
            }
        }
        if let Some(arr) = run.get("artifact_refs").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                    identities.insert(s.to_string());
                }
            }
        }
        if run.get("execution_status").and_then(Value::as_str) == Some("completed")
            && refs.is_disjoint(&identities)
        {
            archived.push(run.clone());
            if let Some(pos) = retained.iter().position(|r| r == run) {
                retained.remove(pos);
            }
        }
    }
    Ok((retained, archived))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::observation_audit::test_fixtures::sample_protocol_and_observation;

    fn gate_ok(readiness_val: &Value, id: &str) -> bool {
        readiness_val["gates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == id)
            .unwrap_or_else(|| panic!("missing readiness gate {id}"))["ok"]
            .as_bool()
            .unwrap()
    }

    #[test]
    fn audit_v9_replays_legacy_support_against_the_current_observation_contract() {
        let (protocol, mut payload, mut receipt) =
            sample_protocol_and_observation(&[0.9, 0.91], &[0.7, 0.72], "r1");
        let mut program = json!({"protocol": protocol});
        let deps = dependency_digests(&program).unwrap();
        payload["scientific_observations"]["samples"]["failed_seeds"] = json!([1]);
        receipt["result_excerpt"] = json!(payload.to_string());
        let run = json!({
            "id":"run-1","task_id":"exp-task-1","execution_status":"completed",
            "protocol_digest":deps.protocol_digest,"hypothesis_digest":deps.hypothesis_digest,
            "scientific_outcome":"supported","artifact_ref":"r1","tool_receipts":[receipt],
        });
        let mut history = empty_history(&program).unwrap();
        history["head"] = json!("a".repeat(64));
        history["count"] = json!(1);
        let mut legacy = history.clone();
        legacy["audit_version"] = json!(8);
        legacy["outcomes"]["supported"] = json!(1);
        program["history"] = legacy;
        let stale = summary_for_program(&program).unwrap();
        assert_eq!(stale["outcomes"]["inconclusive"], 1);
        assert_eq!(stale["outcomes"]["supported"], 0);
        aggregate_observation(&mut history, &run, &program).unwrap();
        assert_eq!(history["outcomes"], stale["outcomes"]);
        assert_eq!(history["audit_failures"], stale["audit_failures"]);
        assert_eq!(history["head"], stale["head"]);
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../contracts/research_program_v1.schema.json"
        ))
        .unwrap();
        assert_eq!(
            schema["$defs"]["history"]["properties"]["audit_version"]["enum"],
            json!((0..=OBSERVATION_AUDIT_VERSION).collect::<Vec<_>>())
        );
    }

    #[test]
    fn test_normalize_source_path_confinement() {
        assert_eq!(
            normalize_source_path(&json!("sections/intro.tex")),
            "sections/intro.tex"
        );
        assert_eq!(normalize_source_path(&json!("a\\b\\c.tex")), "a/b/c.tex");
        assert_eq!(normalize_source_path(&json!("a/b/../c.tex")), "a/c.tex");
        // Path confinement refusals: traversal, root escape, absolute, dots, invalid chars
        for unsafe_path in [
            "../escape.tex",
            "a/../../escape.tex",
            "/etc/passwd",
            ".",
            "..",
            "",
            "bad name with spaces.tex",
            "null\0byte.tex",
        ] {
            assert_eq!(
                normalize_source_path(&json!(unsafe_path)),
                "",
                "must reject unsafe path {unsafe_path:?}"
            );
        }
    }

    #[test]
    fn test_program_readiness_state_machine_and_stage_transitions() {
        // Stage 0: fresh default program fails every readiness gate
        let mut prog = default_program_fields();
        let r0 = readiness(&prog).unwrap();
        assert_eq!(r0["ready"], false);
        assert_eq!(r0["published_current"], false);
        assert_eq!(r0["decision"]["status"], "inconclusive");
        for gate in [
            "protocol",
            "run_evidence",
            "claims",
            "manuscript",
            "compile",
            "claim_traceability",
        ] {
            assert!(!gate_ok(&r0, gate), "stage 0 gate {gate} must be false");
        }

        // Stage 1: freeze valid protocol -> only `protocol` gate turns green
        let (protocol, _obs, receipt) =
            sample_protocol_and_observation(&[0.91, 0.93, 0.92], &[0.80, 0.81, 0.80], "art-1");
        prog["protocol"] = protocol;
        let deps = dependency_digests(&prog).unwrap();
        let r1 = readiness(&prog).unwrap();
        assert!(gate_ok(&r1, "protocol"));
        assert!(!gate_ok(&r1, "run_evidence"));
        assert_eq!(r1["ready"], false);

        // Stage 2: add completed current run with verified receipt -> `run_evidence` & audit checks turn green
        prog["runs"] = json!([{
            "id": "run-1",
            "task_id": "exp-task-1",
            "execution_status": "completed",
            "scientific_outcome": "supported",
            "validity": "current",
            "protocol_digest": deps.protocol_digest,
            "hypothesis_digest": deps.hypothesis_digest,
            "artifact_ref": "art-1",
            "artifact_refs": ["art-1"],
            "tool_receipts": [receipt],
        }]);
        let r2 = readiness(&prog).unwrap();
        assert!(gate_ok(&r2, "run_evidence"));
        assert_eq!(r2["decision"]["status"], "retain");
        assert!(!gate_ok(&r2, "claims"));
        assert_eq!(r2["ready"], false);

        // Stage 3: add supported claim referencing verified artifact + exact evidence_digest -> `claims` & `claim_traceability` turn green
        let mut claim = json!({
            "id": "claim-1",
            "text": "ProposedNet beats BaselineNet by +0.11 accuracy",
            "status": "supported",
            "validity": "current",
            "evidence_refs": ["art-1"],
            "protocol_digest": deps.protocol_digest,
            "hypothesis_digest": deps.hypothesis_digest,
        });
        let (norm_runs, _) = validated_evidence(&prog).unwrap();
        claim["evidence_digest"] = json!(claim_evidence_digest(&claim, &norm_runs));
        prog["claims"] = json!([claim]);
        let r3 = readiness(&prog).unwrap();
        assert!(gate_ok(&r3, "claims"));
        assert!(gate_ok(&r3, "claim_traceability"));
        assert!(!gate_ok(&r3, "manuscript"));

        // Stage 4: draft manuscript with matching scientific_dependency_digest + source_files -> `manuscript` turns green
        let sci_dep = scientific_dependency_digest(&prog).unwrap();
        prog["manuscript"] = json!({
            "title": "Spectral Routing",
            "abstract": "Concrete technical problem and solution.",
            "method": "Formal derivation.",
            "results": "Verified gains on heldout-bench-v1.",
            "limitations": "Bounded to tested regime.",
            "scientific_dependency_digest": sci_dep,
        });
        prog["source_files"] = json!([
            {"path": "main.tex", "content": "\\documentclass{article}\\begin{document}Hi\\end{document}"}
        ]);
        let src_digest = source_tree_digest(&prog["source_files"]);
        let r4 = readiness(&prog).unwrap();
        assert!(gate_ok(&r4, "manuscript"));
        assert!(!gate_ok(&r4, "compile"));
        assert_eq!(r4["ready"], false);

        // Stage 5: valid passing paper_build matching current source_digest -> ALL gates & `ready == true`
        prog["compilation"] = json!({
            "mode": "paper_build",
            "status": "passing",
            "source_digest": src_digest,
            "build": {
                "document_id": "a".repeat(32),
                "build_id": "b".repeat(32),
                "source_digest": src_digest,
                "manifest_digest": "c".repeat(64),
                "pdf_sha256": "d".repeat(64),
            }
        });
        let r5 = readiness(&prog).unwrap();
        assert!(gate_ok(&r5, "compile"));
        assert_eq!(r5["ready"], true, "all gates must pass: {}", r5["gates"]);
        assert_eq!(r5["published_current"], false);

        // Stage 6: publish with matching digest -> `published_current == true`
        prog["publication"] = json!({
            "provider": "overleaf",
            "status": "published",
            "project_url": "https://www.overleaf.com/project/123",
            "source_digest": src_digest,
        });
        let r6 = readiness(&prog).unwrap();
        assert_eq!(r6["ready"], true);
        assert_eq!(r6["published_current"], true);

        // Mutation regression: editing main.tex invalidates compilation & publication freshness immediately
        prog["source_files"][0]["content"] =
            json!("\\documentclass{article}\\begin{document}Edited\\end{document}");
        let norm_after_edit = normalize_program_fields(&prog).unwrap();
        assert_eq!(norm_after_edit["compilation"]["status"], "not_run");
        let r_stale = readiness(&prog).unwrap();
        assert!(!gate_ok(&r_stale, "compile"));
        assert_eq!(r_stale["ready"], false);
        assert_eq!(r_stale["published_current"], false);
    }

    #[test]
    fn test_receipt_page_and_source_index_validation_and_compaction_retention() {
        // Source index reference validation
        let empty_idx = empty_source_index_reference(0);
        assert_eq!(
            normalize_source_index_reference(&empty_idx).unwrap(),
            empty_idx
        );
        assert_eq!(
            normalize_source_index_reference(
                &json!({"version": 0, "root": "a".repeat(64), "count": 1})
            )
            .unwrap_err()
            .message,
            "Invalid Research receipt source index"
        );
        assert_eq!(
            normalize_source_index_reference(&json!({"version": 1, "root": "", "count": 1}))
                .unwrap_err()
                .message,
            "Invalid Research receipt source index"
        );

        // Receipt page cryptographic head validation & tamper refusal
        let rcpt = normalize_tool_receipts(&json!([{
            "tool": "run_command",
            "call_id": "c1",
            "source_task_id": "t1",
            "status": "done",
            "result_digest": "e".repeat(64)
        }]))
        .unwrap();
        let page = json!({
            "previous": empty_receipt_page_reference(),
            "count": 1,
            "receipts": rcpt,
        });
        let head = sha256_hex(canonical_json_sorted(&page).as_bytes());
        let reference = json!({"head": head, "count": 1});
        let row = json!({"version": 1, "value": page});
        validate_receipt_page(&row, &reference).expect("valid receipt page");

        let mut bad_ref = reference.clone();
        bad_ref["head"] = json!("f".repeat(64));
        assert_eq!(
            validate_receipt_page(&row, &bad_ref).unwrap_err().message,
            "Research receipt page is missing or invalid"
        );

        // Compaction rollover archives unreferenced completed runs while retaining claim-cited runs
        let mut runs = Vec::new();
        for i in 0..ROLLOVER_RUNS {
            runs.push(json!({
                "id": format!("run-{i}"),
                "execution_status": "completed",
                "scientific_outcome": "supported",
                "validity": "current",
                "artifact_ref": format!("art-{i}"),
            }));
        }
        let prog = json!({
            "runs": runs,
            "claims": [{"id": "c1", "evidence_refs": ["art-0"]}]
        });
        let (retained, archived) = compact_observations(&prog).unwrap();
        assert_eq!(retained.len(), WORKING_RUNS);
        assert_eq!(archived.len(), ROLLOVER_RUNS - WORKING_RUNS);
        // run-0 (cited by claim c1 via art-0) must NEVER be archived
        assert!(retained.iter().any(|r| r["id"] == "run-0"));
        assert!(!archived.iter().any(|r| r["id"] == "run-0"));
    }
}
