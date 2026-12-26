//! Pure-Rust runtime state & projection helpers:
//! - Tool usage classification (`tool_usage`)
//! - Agent runner result normalization (`runner_result`)
//! - Execution transcript & context projection (`transcript`)
//! - Producer progress aggregation & deliverables snapshot (`progress`)
//! - Shared-context feedback composition & VU progress (`feedback`)
//! - Branch classifier word-boundary disambiguation (`branch_runtime`)
//! - Replan delta brief builder (`replan_runtime`)

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::events::py_round_2;
use crate::validation::render_role_brief;

pub const CARRY_ATTEMPT_CHARS: usize = 1800;
pub const CARRY_FEEDBACK_CHARS: usize = 1800;
pub const REPLAN_SUMMARY_CHARS: usize = 2000;

fn val_to_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    tofu_contracts::py_compat::py_truthy_opt(v)
}

// ── Tool usage classification (tool_usage) ───────────────────────────

fn entry_name(entry: &Value) -> String {
    if let Some(s) = entry.as_str() {
        return s.trim().to_string();
    }
    if let Some(obj) = entry.as_object() {
        for key in ["tool", "toolName"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
    }
    String::new()
}

fn entry_arguments(entry: &Map<String, Value>) -> Map<String, Value> {
    match entry.get("toolArgs") {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

fn failed_receipt(meta: &Map<String, Value>) -> bool {
    if meta.get("type").and_then(Value::as_str) == Some("error") {
        return true;
    }
    if meta.get("writeOk").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if is_truthy(meta.get("refusal"))
        || is_truthy(meta.get("rejection"))
        || is_truthy(meta.get("error"))
    {
        return true;
    }
    for key in ["notRun", "timedOut", "interrupted", "backgrounded"] {
        if is_truthy(meta.get(key)) {
            return true;
        }
    }
    if let Some(ec) = meta.get("exitCode") {
        if val_to_str(Some(ec)) != "0" {
            return true;
        }
    }
    false
}

fn nontrivial_edit(edit: &Map<String, Value>, tool: &str) -> bool {
    let operation = if tool == "edit_file" {
        edit.get("operation")
            .and_then(Value::as_str)
            .unwrap_or("replace")
    } else if matches!(tool, "apply_diff" | "apply_diffs") {
        "replace"
    } else {
        "insert_after"
    };
    let anchor = if tool == "edit_file" {
        edit.get("anchor").and_then(Value::as_str)
    } else if operation == "replace" {
        edit.get("search").and_then(Value::as_str)
    } else {
        edit.get("anchor").and_then(Value::as_str)
    };
    let content = if tool == "edit_file" {
        edit.get("content").and_then(Value::as_str)
    } else if operation == "replace" {
        edit.get("replace").and_then(Value::as_str)
    } else {
        edit.get("content").and_then(Value::as_str)
    };
    let (Some(anchor_s), Some(content_s)) = (anchor, content) else {
        return false;
    };
    if anchor_s.is_empty() {
        return false;
    }
    if operation == "replace" {
        let norm_a: String = anchor_s.split_whitespace().collect();
        let norm_c: String = content_s.split_whitespace().collect();
        return norm_a != norm_c;
    }
    matches!(operation, "insert_before" | "insert_after") && !content_s.trim().is_empty()
}

fn verified_state_change(entry: &Value, name: &str) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    if obj.get("status").and_then(Value::as_str) != Some("done") {
        return false;
    }
    if failed_receipt(obj) {
        return false;
    }
    if let Some(evidence) = obj.get("toolResultEvidence").and_then(Value::as_object) {
        for key in ["status", "executionStatus"] {
            if let Some(v) = evidence.get(key) {
                if !matches!(v.as_str(), Some("ok" | "success")) {
                    return false;
                }
            }
        }
    }
    let Some(results) = obj.get("results").and_then(Value::as_array) else {
        return false;
    };
    let [only_result] = results.as_slice() else {
        return false;
    };
    let Some(meta) = only_result.as_object() else {
        return false;
    };
    if failed_receipt(meta) {
        return false;
    }
    if meta.get("writeOk").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let args = entry_arguments(obj);
    if name == "write_file" {
        let written_receipt = obj
            .get("toolContent")
            .and_then(Value::as_str)
            .is_some_and(|s| {
                s.starts_with("File created:")
                    || s.starts_with("File written:")
                    || s.starts_with("File updated:")
                    || s.starts_with("Overwrote ")
            });
        let has_content = args
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let overwrote = args.get("overwrite").and_then(Value::as_bool) == Some(true);
        let appended = args.get("append").and_then(Value::as_bool) == Some(true);
        return written_receipt || (has_content && (overwrote || appended));
    }
    if !matches!(
        name,
        "edit_file" | "apply_diff" | "apply_diffs" | "insert_content" | "insert_contents"
    ) {
        return false;
    }
    match args.get("edits") {
        None | Some(Value::Null) => {
            matches!(name, "apply_diff" | "insert_content") && nontrivial_edit(&args, name)
        }
        Some(Value::Array(edits)) => {
            if edits.is_empty() {
                return false;
            }
            let Some(summaries) = meta.get("editSummaries").and_then(Value::as_array) else {
                return false;
            };
            if summaries.len() != edits.len() {
                return false;
            }
            if summaries.iter().any(|s| {
                s.as_object()
                    .and_then(|o| o.get("status"))
                    .and_then(Value::as_str)
                    != Some("ok")
            }) {
                return false;
            }
            edits
                .iter()
                .any(|e| e.as_object().is_some_and(|eo| nontrivial_edit(eo, name)))
        }
        _ => false,
    }
}

pub fn classify_orchestration_tool_usage(result: &Value) -> Value {
    let Some(obj) = result.as_object() else {
        return json!({
            "state_changing_tools": [],
            "exploratory_tools": [],
            "reported": false,
        });
    };
    let reported = obj.contains_key("tool_names") || obj.contains_key("tool_log");
    let raw = match obj.get("tool_log") {
        Some(v) if !v.is_null() => Some(v),
        _ => obj.get("tool_names").filter(|v| !v.is_null()),
    };

    let entries: Vec<Value> = match raw {
        None => Vec::new(),
        Some(v @ (Value::String(_) | Value::Object(_))) => vec![v.clone()],
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => Vec::new(),
    };

    let mut state_changing: Vec<String> = Vec::new();
    let mut exploratory: Vec<String> = Vec::new();
    for entry in &entries {
        let name = entry_name(entry);
        if name.is_empty() {
            continue;
        }
        if verified_state_change(entry, &name) {
            state_changing.push(name);
        } else {
            exploratory.push(name);
        }
    }
    json!({
        "state_changing_tools": state_changing,
        "exploratory_tools": exploratory,
        "reported": reported,
    })
}

// ── Agent runner result normalization (runner_result) ────────────────

pub fn normalize_orchestration_model_route(value: &Value) -> Value {
    let Some(obj) = value.as_object() else {
        return json!({
            "selected_model": "",
            "resolved_model": "",
            "role": "",
            "tier": "",
            "kind": "selected",
        });
    };
    let pick_str = |k1: &str, k2: &str| -> String {
        let a = val_to_str(obj.get(k1));
        if !a.is_empty() {
            a
        } else {
            val_to_str(obj.get(k2))
        }
    };
    let selected_model = pick_str("selectedModel", "selected_model");
    let resolved_model = pick_str("resolvedModel", "resolved_model");
    let mut kind = val_to_str(obj.get("kind"));
    if kind != "selected" && kind != "role_tier" {
        kind = if !selected_model.is_empty()
            && !resolved_model.is_empty()
            && selected_model != resolved_model
        {
            "role_tier".to_string()
        } else {
            "selected".to_string()
        };
    }
    json!({
        "selected_model": selected_model,
        "resolved_model": resolved_model,
        "role": val_to_str(obj.get("role")),
        "tier": val_to_str(obj.get("tier")),
        "kind": kind,
    })
}

pub fn normalize_orchestration_agent_result(value: &Value, raw_type_name: Option<&str>) -> Value {
    if value.is_null() {
        return json!({
            "output": "",
            "status": "completed",
            "error": "",
            "thinking": "",
            "model_route": normalize_orchestration_model_route(&Value::Null),
            "tool_usage": classify_orchestration_tool_usage(&Value::Null),
            "tool_log": [],
            "output_projection": {},
        });
    }
    let Some(obj) = value.as_object() else {
        let tname = raw_type_name.unwrap_or_else(|| match value {
            Value::Bool(_) => "bool",
            Value::Number(n) if n.is_i64() || n.is_u64() => "int",
            Value::Number(_) => "float",
            Value::String(_) => "str",
            Value::Array(_) => "list",
            _ => "object",
        });
        return json!({
            "output": "",
            "status": "failed",
            "error": format!("invalid agent runner result: expected a mapping or OrchestrationAgentResult, got {tname}"),
            "thinking": "",
            "model_route": normalize_orchestration_model_route(&Value::Null),
            "tool_usage": classify_orchestration_tool_usage(&Value::Null),
            "tool_log": [],
            "output_projection": {},
        });
    };

    let status = {
        let s = val_to_str(obj.get("status"));
        if s.is_empty() {
            "completed".to_string()
        } else {
            s
        }
    };
    let route_raw = obj
        .get("modelRoute")
        .filter(|v| is_truthy(Some(*v)))
        .or_else(|| obj.get("model_route"))
        .unwrap_or(&Value::Null);
    let log_raw = obj
        .get("tool_log")
        .filter(|v| is_truthy(Some(*v)))
        .or_else(|| obj.get("toolLog"));
    let tool_log: Vec<Value> = log_raw
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    let output_projection = obj
        .get("output_projection")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    json!({
        "output": val_to_str(obj.get("output")),
        "status": status,
        "error": val_to_str(obj.get("error")),
        "thinking": val_to_str(obj.get("thinking")),
        "model_route": normalize_orchestration_model_route(route_raw),
        "tool_usage": classify_orchestration_tool_usage(value),
        "tool_log": tool_log,
        "output_projection": output_projection,
    })
}

// ── Transcript & context projection (transcript) ─────────────────────

pub fn build_transcript_entry(
    node_id: &Value,
    role: &Value,
    output: &Value,
    status: &Value,
    error: &Value,
    elapsed: f64,
    state_changing: &Value,
    exploratory: &Value,
) -> Value {
    json!({
        "node_id": node_id,
        "role": role,
        "output": output,
        "status": status,
        "error": error,
        "elapsed": py_round_2(elapsed),
        "state_changing": state_changing,
        "exploratory": exploratory,
    })
}

pub fn last_verifier_output(entries: &[Value], verifier_roles: &[String]) -> String {
    let role_set: HashSet<&str> = verifier_roles.iter().map(String::as_str).collect();
    for entry in entries.iter().rev() {
        if let Some(r) = entry.get("role").and_then(Value::as_str) {
            if role_set.contains(r) {
                return val_to_str(entry.get("output"));
            }
        }
    }
    entries
        .last()
        .map(|e| val_to_str(e.get("output")))
        .unwrap_or_default()
}

pub fn last_verifier_role(entries: &[Value], verifier_roles: &[String]) -> String {
    let role_set: HashSet<&str> = verifier_roles.iter().map(String::as_str).collect();
    for entry in entries.iter().rev() {
        if let Some(r) = entry.get("role").and_then(Value::as_str) {
            if role_set.contains(r) {
                return r.to_string();
            }
        }
    }
    String::new()
}

pub fn append_role_context(context: &str, role: &str, output: &str) -> String {
    let block = format!("[{role}]\n{output}").trim().to_string();
    if context.is_empty() {
        block
    } else {
        format!("{context}\n\n{block}")
    }
}

pub fn subflow_deliverable(result: &Value, verifier_roles: &[String]) -> String {
    let role_set: HashSet<&str> = verifier_roles.iter().map(String::as_str).collect();
    if let Some(transcript) = result.get("transcript").and_then(Value::as_array) {
        for entry in transcript.iter().rev() {
            let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
            if role_set.contains(role) {
                continue;
            }
            if let Some(out) = entry.get("output") {
                if is_truthy(Some(out)) {
                    return val_to_str(Some(out));
                }
            }
        }
    }
    val_to_str(result.get("final"))
}

// ── Producer progress ledger (progress) ──────────────────────────────

pub fn aggregate_iteration(producers: &[Value]) -> Value {
    if producers.is_empty() {
        return json!({});
    }
    if producers.len() == 1 {
        return producers[0].clone();
    }
    let mut names: Vec<Value> = Vec::new();
    let mut state_changing: i64 = 0;
    let mut exploratory: i64 = 0;
    let mut reported = false;
    let mut node_ids: Vec<String> = Vec::new();
    for prod in producers {
        let Some(obj) = prod.as_object() else {
            continue;
        };
        node_ids.push(val_to_str(obj.get("node_id")));
        state_changing += obj.get("sc_count").and_then(Value::as_i64).unwrap_or(0);
        exploratory += obj
            .get("explore_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if let Some(ns) = obj.get("names").and_then(Value::as_array) {
            names.extend(ns.iter().cloned());
        }
        if is_truthy(obj.get("reported")) {
            reported = true;
        }
    }
    json!({
        "node_id": node_ids.join(","),
        "role": "parallel",
        "sc_count": state_changing,
        "explore_count": exploratory,
        "names": names,
        "reported": reported,
    })
}

pub fn append_deliverables_snapshot(context: &str, snapshot: &Value) -> String {
    let Some(obj) = snapshot.as_object() else {
        return context.to_string();
    };
    if obj.is_empty() || !is_truthy(obj.get("reported")) {
        return context.to_string();
    }
    let state_changing = obj.get("sc_count").and_then(Value::as_i64).unwrap_or(0);
    let explore_count = obj
        .get("explore_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    // Preserve first-appearance order like Python dict.
    let mut order: Vec<String> = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    if let Some(names) = obj.get("names").and_then(Value::as_array) {
        for n in names {
            let s = val_to_str(Some(n));
            if !counts.contains_key(&s) {
                order.push(s.clone());
            }
            *counts.entry(s).or_insert(0) += 1;
        }
    }
    let names_text = if order.is_empty() {
        "(none)".to_string()
    } else {
        order
            .into_iter()
            .map(|name| {
                let c = counts[&name];
                if c > 1 {
                    format!("{name}×{c}")
                } else {
                    name
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    let hint = if state_changing == 0 {
        "GUIDANCE: the producer made ZERO state-changing calls \
this turn. The correct verdict is almost always \
CONTINUE with \"execute, stop analyzing\" feedback."
    } else {
        "GUIDANCE: the producer made real edits — verify they \
close the checklist before approving."
    };

    let block = format!(
        "\n\n───── Deliverables Snapshot (engine-injected) ─────\n\
- Producer latest turn: {state_changing} state-changing, {explore_count} exploratory tool calls.\n\
- State-changing calls: {names_text}\n\
- {hint}\n\
───────────────────────────────────────────────────"
    );
    format!("{context}{block}")
}

pub fn build_replan_summary(
    transcript: &[Value],
    verifier_roles: &[String],
    limit: usize,
) -> String {
    let role_set: HashSet<&str> = verifier_roles.iter().map(String::as_str).collect();
    let mut lines: Vec<String> = Vec::new();
    for entry in transcript {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        if role_set.contains(role) {
            continue;
        }
        let sc = obj
            .get("state_changing")
            .map(|v| val_to_str(Some(v)))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".to_string());
        let output_raw = val_to_str(obj.get("output"));
        let preview: String = output_raw
            .trim()
            .replace('\n', " ")
            .chars()
            .take(160)
            .collect();
        let role_disp = match obj.get("role") {
            Some(Value::Null) | None => "None".to_string(),
            Some(v) => val_to_str(Some(v)),
        };
        lines.push(format!(
            "- {role_disp}: {sc} state-changing calls. {preview}"
        ));
    }
    let summary = lines.join("\n");
    let cap = limit.max(1);
    let chars: Vec<char> = summary.chars().collect();
    if chars.len() > cap {
        chars[chars.len() - cap..].iter().collect()
    } else {
        summary
    }
}

// ── Feedback channel composition & VU progress (feedback) ────────────

fn tail_chars(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() > max_chars {
        chars[chars.len() - max_chars..].iter().collect()
    } else {
        s.to_string()
    }
}

pub fn compose_shared_context(
    upstream: &str,
    prior: &str,
    feedback: &str,
    directive: &str,
    include_history: bool,
    attempt_chars: usize,
    feedback_chars: usize,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !upstream.is_empty() {
        parts.push(upstream.to_string());
    }
    if !prior.is_empty() && include_history {
        parts.push(format!(
            "## Your previous attempt\n{}",
            tail_chars(prior, attempt_chars.max(1))
        ));
    }
    if !feedback.is_empty() && include_history {
        parts.push(format!(
            "## Reviewer feedback to address\n{}",
            tail_chars(feedback, feedback_chars.max(1))
        ));
    }
    if !directive.is_empty() {
        parts.push(format!("## ⚠️ Directive\n{directive}"));
    }
    parts.join("\n\n")
}

pub fn compute_vu_progress_entry(
    resolved: Option<i64>,
    previous_history: &[Value],
    producer_snapshot: &Value,
) -> Value {
    let previous = previous_history.iter().rev().find_map(|entry| {
        entry
            .as_object()
            .and_then(|o| o.get("cum_resolved"))
            .and_then(Value::as_i64)
    });
    let (delta, cumulative) = match resolved {
        None => (None, previous),
        Some(r) => {
            let d = match previous {
                Some(prev) => (r - prev).max(0),
                None => r.max(0),
            };
            (Some(d), Some(r))
        }
    };
    let mut target_set: BTreeSet<String> = BTreeSet::new();
    if let Some(names) = producer_snapshot
        .as_object()
        .and_then(|o| o.get("names"))
        .and_then(Value::as_array)
    {
        for n in names {
            if is_truthy(Some(n)) {
                target_set.insert(val_to_str(Some(n)));
            }
        }
    }
    let targets: Vec<String> = target_set.into_iter().collect();
    json!({
        "resolved_delta": delta,
        "cum_resolved": cumulative,
        "targets": targets,
    })
}

// ── Branch classifier disambiguation (branch_runtime) ────────────────

pub fn classifier_choice(verdict: &str, labels: &Map<String, Value>) -> Option<String> {
    let text = verdict.to_lowercase();
    let mut matches: Vec<(String, usize, usize)> = Vec::new();
    for (target, raw_label) in labels {
        let label = val_to_str(Some(raw_label)).trim().to_lowercase();
        if label.is_empty() {
            continue;
        }
        // Equivalent to Python's `(?<!\w)re.escape(label)(?!\w)` without lookaround:
        // scan occurrences and check adjacent chars for `char::is_alphanumeric() || c == '_'`.
        for (start, _) in text.match_indices(&label) {
            let end = start + label.len();
            let prev_is_word = text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let next_is_word = text[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if !prev_is_word && !next_is_word {
                matches.push((target.clone(), start, end));
            }
        }
    }
    let maximal: Vec<&(String, usize, usize)> = matches
        .iter()
        .filter(|cand| {
            !matches.iter().any(|other| {
                other.1 <= cand.1 && other.2 >= cand.2 && (other.2 - other.1) > (cand.2 - cand.1)
            })
        })
        .collect();
    let targets: HashSet<&str> = maximal.iter().map(|(t, _, _)| t.as_str()).collect();
    if targets.len() == 1 {
        targets.into_iter().next().map(ToString::to_string)
    } else {
        None
    }
}

// ── Replan delta brief builder (replan_runtime) ──────────────────────

pub fn build_replan_payload(
    planner_node: &Value,
    context: &str,
    defect: Option<&str>,
    progress: &str,
    replan: i64,
) -> (Value, String) {
    let mut context_parts: Vec<String> = Vec::new();
    if !context.is_empty() {
        context_parts.push(context.to_string());
    }
    if let Some(d) = defect.filter(|s| !s.is_empty()) {
        context_parts.push(format!("## Structural plan defect to fix\n{d}"));
    }
    if !progress.is_empty() {
        context_parts.push(format!(
            "## Progress so far (do NOT discard — produce a DELTA, do not regrow the plan)\n{progress}"
        ));
    }

    let mut node_obj = planner_node.as_object().cloned().unwrap_or_default();
    let mut params = node_obj
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let rendered = render_role_brief(planner_node);
    let base_brief = if rendered.is_empty() {
        "Plan the work.".to_string()
    } else {
        rendered
    };
    params.insert(
        "objective".into(),
        json!(format!(
            "{base_brief}\n\n[RE-PLAN #{replan}] Address the structural defect above \
and produce a minimal DELTA to the existing plan — do not rewrite or grow it."
        )),
    );
    let keep = [
        "objective",
        "tier",
        "isolation",
        "emits",
        "name",
        "tools",
        "model_override",
        "io",
    ];
    let mut filtered_params = Map::new();
    for (k, v) in params {
        if keep.contains(&k.as_str()) || crate::specs::ROLE_EXECUTION_KEYS.contains(&k.as_str()) {
            filtered_params.insert(k, v);
        }
    }
    node_obj.insert("params".into(), Value::Object(filtered_params));
    (Value::Object(node_obj), context_parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_of(val: Value) -> Map<String, Value> {
        val.as_object().expect("json object").clone()
    }

    #[test]
    fn classifier_choice_handles_metacharacters_empty_labels_and_repeated_occurrences() {
        let labels = map_of(json!({
            "t_yes": "[yes]",
            "t_plus": "a+b",
            "t_ok": "(ok)",
            "t_empty": "",
            "t_space": "   ",
        }));

        // Literal metacharacters match case-insensitively and empty/blank labels are ignored.
        assert_eq!(
            classifier_choice("Pick [YES] please.", &labels),
            Some("t_yes".to_string())
        );
        assert_eq!(
            classifier_choice("Result is A+B.", &labels),
            Some("t_plus".to_string())
        );
        assert_eq!(
            classifier_choice("Status: (OK)!", &labels),
            Some("t_ok".to_string())
        );

        // Regex metacharacters are NOT interpreted as patterns.
        assert_eq!(classifier_choice("aaab", &labels), None);
        assert_eq!(classifier_choice("y e s", &labels), None);
        assert_eq!(classifier_choice("ok", &labels), None);

        // Adjacent word characters suppress matches.
        assert_eq!(classifier_choice("foo[yes]bar", &labels), None);
        assert_eq!(classifier_choice("xa+by", &labels), None);
        assert_eq!(classifier_choice("x(ok)1", &labels), None);

        // Repeated occurrences of the same target remain unambiguous.
        assert_eq!(
            classifier_choice("[yes] — confirmed [YES] again [yes]!", &labels),
            Some("t_yes".to_string())
        );
        assert_eq!(
            classifier_choice("a+b then a+b", &labels),
            Some("t_plus".to_string())
        );

        // Distinct matching targets remain ambiguous.
        assert_eq!(classifier_choice("[yes] or (ok)", &labels), None);

        // Longer enclosing label wins over contained shorter label.
        let nested = map_of(json!({"short": "a+b", "long": "a+b+c"}));
        assert_eq!(
            classifier_choice("choose a+b+c now", &nested),
            Some("long".to_string())
        );
        assert_eq!(classifier_choice("either a+b or a+b+c", &nested), None);

        // Self-overlapping literal with repeated occurrences.
        let overlap = map_of(json!({"pp": "++"}));
        assert_eq!(classifier_choice("+++", &overlap), Some("pp".to_string()));
        assert_eq!(classifier_choice("a++b", &overlap), None);
    }
}
