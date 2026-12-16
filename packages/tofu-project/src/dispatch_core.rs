//! Pure-Rust project dispatch core domain modules:
//! - `acceptance` (numbered acceptance checks, verdicts, counts)
//! - `accounting` (conserved physical model/tool occurrence ledger & folding)
//! - `scope` (canonical project-relative paths, profile validation, tool arg path extraction)
//! - `dependencies` (prerequisite DAG validation, reachability, status reduction)
//! - `history` & `pending_wakes` (history cursors, provenance, wake routing keys)

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::error::{ProjectError, ProjectResult};

use tofu_bytes_util::sha256_hex;

/// Serialize a JSON value with sorted object keys and compact separators `( ",", ":" )`,
/// matching Python's `json.dumps(v, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
pub fn canonical_compact_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, false, &mut out);
    out
}

/// Serialize a JSON value with sorted object keys and Python's default separators `(", ", ": ")`,
/// matching Python's `json.dumps(v, sort_keys=True)` (ASCII-escaped non-ASCII like Python default!).
pub fn canonical_py_default_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, true, &mut out);
    out
}

fn write_py_escaped_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if ensure_ascii && (c as u32) >= 0x80 => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_canonical_json(value: &Value, py_default: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_py_escaped_str(s, py_default, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(if py_default { ", " } else { "," });
                }
                write_canonical_json(item, py_default, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(if py_default { ", " } else { "," });
                }
                write_py_escaped_str(k, py_default, out);
                out.push_str(if py_default { ": " } else { ":" });
                write_canonical_json(&map[*k], py_default, out);
            }
            out.push('}');
        }
    }
}

fn is_strict_int(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        None
    } else {
        v.as_i64()
    }
}

// ═══════════════════════════════════════════════════════════════════
//  Acceptance (`acceptance`)
// ═══════════════════════════════════════════════════════════════════

pub fn acc_own_checks(arguments: &Value) -> ProjectResult<Vec<String>> {
    let mut checks = Vec::new();
    if let Some(arr) = arguments.get("acceptance").and_then(Value::as_array) {
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| ProjectError::value("acceptance check must be a string"))?;
            checks.push(s.trim().to_owned());
        }
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in &checks {
        *counts.entry(c.as_str()).or_insert(0) += 1;
    }
    let repeated: Vec<String> = counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(k, _)| k.to_owned())
        .collect();
    if !repeated.is_empty() {
        return Err(ProjectError::acceptance_refused(
            "acceptance_checks_repeated",
            "acceptance lists the same check more than once",
            json!({"repeated": repeated}),
            "No Worker was created. Merge the repeated checks, then delegate again.",
        ));
    }
    Ok(checks)
}

pub fn acc_worker_section(checks: &[String]) -> String {
    if checks.is_empty() {
        return String::new();
    }
    let numbered: Vec<String> = checks
        .iter()
        .enumerate()
        .map(|(idx, check)| format!("{}. {check}", idx + 1))
        .collect();
    format!(
        "\n\nAcceptance checks (your result is reviewed against each one by its number; for every \
         check, report the evidence that it is met, or state that it is unmet or could not be \
         verified here, naming what would be needed to verify it):\n{}",
        numbered.join("\n")
    )
}

pub fn acc_judged(
    checks: &[String],
    decision: &str,
    results: &[Value],
) -> ProjectResult<Vec<Value>> {
    let mut items: Vec<Value> = results.to_vec();
    items.sort_by_key(|item| {
        item.get("check")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX)
    });
    let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
    for item in &items {
        let num = item
            .get("check")
            .and_then(Value::as_i64)
            .ok_or_else(|| ProjectError::value("acceptance result missing check integer"))?;
        *counts.entry(num).or_insert(0) += 1;
    }
    let check_len = checks.len() as i64;
    let foreign: Vec<i64> = counts.keys().copied().filter(|&n| n > check_len).collect();
    let repeated: Vec<i64> = counts
        .iter()
        .filter(|(_, &c)| c > 1)
        .map(|(&n, _)| n)
        .collect();
    if !foreign.is_empty() || !repeated.is_empty() {
        let message = if !checks.is_empty() {
            format!(
                "acceptance_results must judge checks 1-{} of this assignment, each at most once",
                checks.len()
            )
        } else {
            "This assignment has no acceptance checks".to_owned()
        };
        return Err(ProjectError::acceptance_refused(
            "acceptance_results_invalid",
            message,
            json!({"checks": checks.len(), "not_found": foreign, "repeated": repeated}),
            "Nothing was recorded. Send one result per check number of request.acceptance in get_project_assignment, or omit acceptance_results when the assignment has no checks.",
        ));
    }
    if decision != "accept" {
        return Ok(items);
    }
    let missing: Vec<i64> = (1..=check_len)
        .filter(|n| !counts.contains_key(n))
        .collect();
    if !missing.is_empty() {
        return Err(ProjectError::acceptance_refused(
            "acceptance_results_incomplete",
            "An accept must judge every acceptance check",
            json!({"checks": checks.len(), "missing": missing}),
            "Nothing was recorded. Judge each missing check with the evidence you read (verdict unknown when you could not verify it), then review again.",
        ));
    }
    let unmet: Vec<i64> = items
        .iter()
        .filter(|item| item.get("verdict").and_then(Value::as_str) == Some("unmet"))
        .filter_map(|item| item.get("check").and_then(Value::as_i64))
        .collect();
    if !unmet.is_empty() {
        return Err(ProjectError::acceptance_refused(
            "acceptance_unmet",
            "Work with an unmet acceptance check cannot be accepted",
            json!({"unmet": unmet}),
            "Nothing was recorded. Review with decision=rework (then delegate the repair with rework_of) or decision=reject, keeping these acceptance_results.",
        ));
    }
    Ok(items)
}

pub fn acc_counts(checks_len: usize, results: &[Value]) -> Value {
    let mut verdicts: HashMap<i64, &str> = HashMap::new();
    for item in results {
        if let (Some(c), Some(v)) = (
            item.get("check").and_then(Value::as_i64),
            item.get("verdict").and_then(Value::as_str),
        ) {
            verdicts.insert(c, v);
        }
    }
    let mut met = 0usize;
    let mut unmet = 0usize;
    let mut unknown = 0usize;
    for num in 1..=(checks_len as i64) {
        match verdicts.get(&num).copied().unwrap_or("unknown") {
            "met" => met += 1,
            "unmet" => unmet += 1,
            _ => unknown += 1,
        }
    }
    json!({"met": met, "unmet": unmet, "unknown": unknown})
}

// ═══════════════════════════════════════════════════════════════════
//  Accounting (`accounting`)
// ═══════════════════════════════════════════════════════════════════

pub fn acct_record_model_event(
    mut attempts: Vec<Value>,
    event: &Value,
    prior_accounts: bool,
) -> ProjectResult<Vec<Value>> {
    let root_id = event
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ordinal = event.get("attempt_ordinal").cloned().unwrap_or(Value::Null);
    let phase = event.get("phase").and_then(Value::as_str).unwrap_or("");

    let old_idx = attempts.iter().position(|row| {
        row.get("root_task_id").and_then(Value::as_str) == Some(root_id)
            && row.get("attempt_ordinal") == Some(&ordinal)
    });

    if phase == "dispatch_intent" {
        if let Some(idx) = old_idx {
            if &attempts[idx] != event {
                return Err(ProjectError::Aborted(
                    "Physical model occurrence is terminal or belongs to another account".into(),
                ));
            }
            return Ok(attempts);
        }
        let same: Vec<&Value> = attempts
            .iter()
            .filter(|row| row.get("root_task_id").and_then(Value::as_str) == Some(root_id))
            .collect();
        let nonce = event.get("account_nonce");
        if (!prior_accounts && same.len() != attempts.len())
            || same.iter().any(|row| row.get("account_nonce") != nonce)
        {
            return Err(ProjectError::Aborted(
                "Physical model occurrence belongs to another account".into(),
            ));
        }
        attempts.push(event.clone());
    } else if let Some(idx) = old_idx {
        let old = &attempts[idx];
        for key in [
            "account_nonce",
            "root_task_id",
            "attempt_ordinal",
            "attempt_task_id",
            "reserved_tokens",
        ] {
            if old.get(key) != event.get(key) {
                return Err(ProjectError::Aborted(
                    "Model settlement belongs to another immutable occurrence".into(),
                ));
            }
        }
        let old_phase = old.get("phase").and_then(Value::as_str).unwrap_or("");
        if phase == "voided" && old_phase == "dispatch_intent" {
            return Err(ProjectError::Aborted(
                "Cannot void a durable uncertain physical intent".into(),
            ));
        }
        if matches!(old_phase, "settled" | "voided") && old != event {
            return Err(ProjectError::Aborted(
                "Physical model occurrence is already terminal".into(),
            ));
        }
        attempts[idx] = event.clone();
    } else if phase != "voided" {
        return Err(ProjectError::Aborted(
            "Cannot settle an unrecorded model occurrence".into(),
        ));
    }
    Ok(attempts)
}

pub fn acct_model_consumption(attempts: &[Value]) -> (i64, bool) {
    let mut observed = 0i64;
    let mut complete = true;
    for row in attempts {
        observed += row
            .get("reported_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let phase = row.get("phase").and_then(Value::as_str).unwrap_or("");
        let uc = row
            .get("usage_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !matches!(phase, "settled" | "voided") || !uc {
            complete = false;
        }
    }
    (observed, complete)
}

pub fn acct_fold_settled_models(holder: &Value, retained: usize) -> Value {
    let attempts = holder
        .get("modelAttempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let terminal_indices: Vec<(usize, i64)> = attempts
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            matches!(
                r.get("phase").and_then(Value::as_str),
                Some("settled" | "voided")
            )
        })
        .map(|(i, r)| {
            (
                i,
                r.get("attempt_ordinal")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            )
        })
        .collect();
    if terminal_indices.len() <= retained {
        return json!({
            "changed": false,
            "modelAttempts": attempts,
            "settledModelUsage": holder.get("settledModelUsage").cloned().unwrap_or(Value::Null),
        });
    }
    let excess = terminal_indices.len() - retained;
    let mut sorted = terminal_indices;
    sorted.sort_by_key(|&(_, ord)| ord);
    let to_fold: Vec<usize> = sorted.into_iter().take(excess).map(|(i, _)| i).collect();
    let fold_set: HashSet<usize> = to_fold.iter().copied().collect();

    let mut summary = holder
        .get("settledModelUsage")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("requests".into(), json!(0));
            m.insert("tokens".into(), json!(0));
            m.insert("complete".into(), json!(true));
            m.insert("watermarks".into(), json!({}));
            m
        });

    let mut requests = summary.get("requests").and_then(Value::as_i64).unwrap_or(0);
    let mut tokens = summary.get("tokens").and_then(Value::as_i64).unwrap_or(0);
    let mut complete = summary
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut watermarks = summary
        .get("watermarks")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    for idx in to_fold {
        let row = &attempts[idx];
        requests += 1;
        tokens += row
            .get("reported_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        complete = complete
            && row
                .get("usage_complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let root_id = row
            .get("root_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ord = row
            .get("attempt_ordinal")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mark = watermarks.get(root_id).and_then(Value::as_i64).unwrap_or(0);
        watermarks.insert(root_id.to_owned(), json!(mark.max(ord)));
    }
    summary.insert("requests".into(), json!(requests));
    summary.insert("tokens".into(), json!(tokens));
    summary.insert("complete".into(), json!(complete));
    summary.insert("watermarks".into(), Value::Object(watermarks));

    let remaining: Vec<Value> = attempts
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !fold_set.contains(i))
        .map(|(_, v)| v)
        .collect();

    json!({
        "changed": true,
        "modelAttempts": remaining,
        "settledModelUsage": Value::Object(summary),
    })
}

pub fn acct_folded_model_event(holder: &Value, event: &Value) -> bool {
    let root_id = event
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ord = event.get("attempt_ordinal");
    if let Some(attempts) = holder.get("modelAttempts").and_then(Value::as_array) {
        if attempts.iter().any(|row| {
            row.get("root_task_id").and_then(Value::as_str) == Some(root_id)
                && row.get("attempt_ordinal") == ord
        }) {
            return false;
        }
    }
    let mark = holder
        .get("settledModelUsage")
        .and_then(|s| s.get("watermarks"))
        .and_then(|w| w.get(root_id))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    event
        .get("attempt_ordinal")
        .and_then(Value::as_i64)
        .is_some_and(|o| o <= mark)
}

pub fn acct_fold_settled_tools(
    holder: &Value,
    terminal_phases: &HashSet<String>,
    retained: usize,
) -> Value {
    let attempts = holder
        .get("toolAttempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let terminal: Vec<(usize, &str, i64)> = attempts
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.get("phase")
                .and_then(Value::as_str)
                .is_some_and(|p| terminal_phases.contains(p))
        })
        .map(|(i, r)| {
            (
                i,
                r.get("root_task_id").and_then(Value::as_str).unwrap_or(""),
                r.get("tool_ordinal").and_then(Value::as_i64).unwrap_or(0),
            )
        })
        .collect();
    if terminal.len() <= retained {
        return json!({
            "changed": false,
            "toolAttempts": attempts,
            "settledToolUsage": holder.get("settledToolUsage").cloned().unwrap_or(Value::Null),
        });
    }
    let excess = terminal.len() - retained;
    let mut open_floor: HashMap<&str, i64> = HashMap::new();
    for row in &attempts {
        let is_term = row
            .get("phase")
            .and_then(Value::as_str)
            .is_some_and(|p| terminal_phases.contains(p));
        if !is_term {
            let root = row
                .get("root_task_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ord = row.get("tool_ordinal").and_then(Value::as_i64).unwrap_or(0);
            open_floor
                .entry(root)
                .and_modify(|m| *m = (*m).min(ord))
                .or_insert(ord);
        }
    }
    let mut foldable: Vec<(usize, String, i64)> = terminal
        .into_iter()
        .filter(|(_, root, ord)| open_floor.get(root).map(|&f| *ord < f).unwrap_or(true))
        .map(|(i, root, ord)| (i, root.to_owned(), ord))
        .collect();
    foldable.sort_by_key(|&(_, _, ord)| ord);
    let to_fold: Vec<(usize, String, i64)> = foldable.into_iter().take(excess).collect();
    let fold_set: HashSet<usize> = to_fold.iter().map(|(i, _, _)| *i).collect();

    let mut summary = holder
        .get("settledToolUsage")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("calls".into(), json!(0));
            m.insert("watermarks".into(), json!({}));
            m
        });
    let mut calls = summary.get("calls").and_then(Value::as_i64).unwrap_or(0);
    let mut watermarks = summary
        .get("watermarks")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (_, root, ord) in to_fold {
        calls += 1;
        let mark = watermarks.get(&root).and_then(Value::as_i64).unwrap_or(0);
        watermarks.insert(root, json!(mark.max(ord)));
    }
    summary.insert("calls".into(), json!(calls));
    summary.insert("watermarks".into(), Value::Object(watermarks));

    let remaining: Vec<Value> = attempts
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !fold_set.contains(i))
        .map(|(_, v)| v)
        .collect();
    json!({
        "changed": true,
        "toolAttempts": remaining,
        "settledToolUsage": Value::Object(summary),
    })
}

pub fn acct_folded_tool_event(holder: &Value, event: &Value) -> bool {
    let root_id = event
        .get("root_task_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mark = holder
        .get("settledToolUsage")
        .and_then(|s| s.get("watermarks"))
        .and_then(|w| w.get(root_id))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    event
        .get("tool_ordinal")
        .and_then(Value::as_i64)
        .is_some_and(|o| o <= mark)
}

pub fn acct_tool_operation_id(row: &Value) -> String {
    let arr = json!([
        row.get("root_task_id").cloned().unwrap_or(Value::Null),
        row.get("tool_ordinal").cloned().unwrap_or(Value::Null),
        row.get("tool_call_id").cloned().unwrap_or(Value::Null),
        row.get("account_nonce").cloned().unwrap_or(Value::Null),
    ]);
    // Python json.dumps([...], separators=(',', ':')) uses ensure_ascii=True by default.
    let mut out = String::new();
    write_compact_ascii_json(&arr, &mut out);
    sha256_hex(out.as_bytes())[..32].to_owned()
}

fn write_compact_ascii_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_py_escaped_str(s, true, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact_ascii_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_py_escaped_str(k, true, out);
                out.push(':');
                write_compact_ascii_json(v, out);
            }
            out.push('}');
        }
    }
}

pub fn acct_holder_consumption(holder: &Value) -> (i64, i64, bool) {
    let attempts = holder
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (tokens, complete) = acct_model_consumption(attempts);
    let summary = holder.get("settledModelUsage").and_then(Value::as_object);
    let s_tokens = summary
        .and_then(|m| m.get("tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let s_reqs = summary
        .and_then(|m| m.get("requests"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let s_complete = summary
        .and_then(|m| m.get("complete"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (
        tokens + s_tokens,
        attempts.len() as i64 + s_reqs,
        complete && s_complete,
    )
}

// ═══════════════════════════════════════════════════════════════════
//  Scope (`scope`)
// ═══════════════════════════════════════════════════════════════════

const RUNTIME_TREES: &[&str] = &["data", "logs", "uploads"];
const BUILD_OUTPUT_PARTS: &[&str] = &["target", "dist", "build"];
const METADATA_PARTS: &[&str] = &[
    ".git",
    ".worktrees",
    "write-intents-v1",
    "modifications.json",
    "modifications.journal",
    "modifications.journal.fold",
    "project.json",
    ".env",
    ".venv",
    "node_modules",
    "__pycache__",
    ".native",
];
const METADATA_PREFIXES: &[&str] = &[".tofu", ".env."];
const FILE_TOOLS: &[&str] = &["read_files", "write_file", "edit_file"];

pub fn scope_relative(path: &Value, project_grant: bool) -> ProjectResult<String> {
    let Some(p) = path.as_str() else {
        return Err(ProjectError::value(
            "File scope requires an unaliased canonical project-relative path",
        ));
    };
    if p.is_empty()
        || p.chars().count() > 1024
        || p != p.trim()
        || p.chars().any(|c| (c as u32) < 32)
        || p.contains('\\')
        || p.contains(':')
        || p.contains('~')
        || p.contains('%')
        || p.starts_with('/')
        || p.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(ProjectError::value(
            "File scope requires an unaliased canonical project-relative path",
        ));
    }
    let parts: Vec<&str> = p.split('/').collect();
    if RUNTIME_TREES.contains(&parts[0].to_lowercase().as_str()) {
        return Err(ProjectError::value(format!(
            "File scope cannot access root runtime tree '{}/'",
            parts[0]
        )));
    }
    for part in parts {
        let lower = part.to_lowercase();
        let is_meta = METADATA_PARTS.contains(&lower.as_str())
            || METADATA_PREFIXES.iter().any(|pfx| lower.starts_with(pfx));
        let is_non_project = !project_grant
            && (RUNTIME_TREES.contains(&lower.as_str())
                || BUILD_OUTPUT_PARTS.contains(&lower.as_str()));
        if is_meta || is_non_project {
            return Err(ProjectError::value(format!(
                "File scope cannot access runtime or checkout metadata segment '{part}'"
            )));
        }
    }
    Ok(p.to_owned())
}

pub fn scope_relative_allowed(path: &Value, prefixes: &[Value], project_grant: bool) -> bool {
    let Ok(clean) = scope_relative(path, project_grant) else {
        return false;
    };
    for prefix in prefixes {
        if prefix.as_str() == Some(".") {
            return true;
        }
        let Ok(clean_pfx) = scope_relative(prefix, false) else {
            return false;
        };
        if clean == clean_pfx || clean.starts_with(&format!("{clean_pfx}/")) {
            return true;
        }
    }
    false
}

pub fn scope_validate_profile_rules(profile: &Value) -> ProjectResult<bool> {
    let read_paths = profile
        .get("readPaths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let write_paths = profile
        .get("writePaths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for path in read_paths.iter().chain(write_paths.iter()) {
        if path.as_str() != Some(".") {
            scope_relative(path, false)?;
        }
    }
    if profile.get("mode").and_then(Value::as_str) == Some("files") {
        let tools = profile
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if tools
            .iter()
            .any(|t| !t.as_str().is_some_and(|n| FILE_TOOLS.contains(&n)))
        {
            return Err(ProjectError::value(
                "Only first-party explicit file tools have a file fence",
            ));
        }
        if tools
            .iter()
            .any(|t| matches!(t.as_str(), Some("write_file" | "edit_file")))
            && write_paths.is_empty()
        {
            return Err(ProjectError::value(
                "Write tools require an explicit write prefix",
            ));
        }
        let has_dot = read_paths.iter().any(|p| p.as_str() == Some("."));
        for wp in &write_paths {
            let allowed = if wp.as_str() == Some(".") {
                has_dot
            } else {
                scope_relative_allowed(wp, &read_paths, false)
            };
            if !allowed {
                return Err(ProjectError::value(
                    "Write prefixes must also permit their pre-image reads",
                ));
            }
        }
    }
    Ok(true)
}

pub fn scope_coordinator_grant_scope(assignment: &Value) -> Value {
    let request = assignment.get("request").unwrap_or(&Value::Null);
    let grant = assignment.get("grant").unwrap_or(&Value::Null);
    let mode = request
        .get("profile")
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str);
    if mode != Some("coordinator") {
        return Value::Null;
    }
    json!({
        "project_path": request.get("projectPath").cloned().unwrap_or(Value::Null),
        "binding_revision": grant.get("bindingRevision").cloned().unwrap_or(Value::Null),
        "conversation_id": request.get("coordinatorId").cloned().unwrap_or(Value::Null),
        "user_id": grant.get("owner").cloned().unwrap_or(Value::Null),
    })
}

fn check_exact_fields<'a>(
    value: &'a Value,
    allowed: &[&str],
) -> ProjectResult<&'a Map<String, Value>> {
    let Some(obj) = value.as_object() else {
        return Err(ProjectError::value(
            "File scope refuses unknown/internal control fields and alternate transports",
        ));
    };
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(ProjectError::value(
            "File scope refuses unknown/internal control fields and alternate transports",
        ));
    }
    Ok(obj)
}

pub fn scope_paths(name: &str, args: &Value) -> ProjectResult<Vec<Value>> {
    if name == "read_files" {
        let obj = check_exact_fields(
            args,
            &["path", "start_line", "end_line", "reads", "bind_sources"],
        )?;
        if let Some(bs) = obj.get("bind_sources") {
            if !bs.is_boolean() {
                return Err(ProjectError::value("bind_sources must be boolean"));
            }
        }
        let reads: Vec<Value> = if let Some(r) = obj.get("reads") {
            let Some(arr) = r.as_array() else {
                return Err(ProjectError::value(
                    "Scoped reads must be a nonempty explicit file list",
                ));
            };
            if arr.is_empty() {
                return Err(ProjectError::value(
                    "Scoped reads must be a nonempty explicit file list",
                ));
            }
            if ["path", "start_line", "end_line"]
                .iter()
                .any(|k| obj.contains_key(*k))
            {
                return Err(ProjectError::value(
                    "Choose a single read or an explicit batch, not both",
                ));
            }
            arr.clone()
        } else {
            let single: Map<String, Value> = obj
                .iter()
                .filter(|(k, _)| k.as_str() != "bind_sources")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            vec![Value::Object(single)]
        };
        let mut out = Vec::with_capacity(reads.len());
        for read in &reads {
            let ro = check_exact_fields(read, &["path", "start_line", "end_line"])?;
            let start = match ro.get("start_line") {
                Some(v) => {
                    let Some(n) = is_strict_int(v) else {
                        return Err(ProjectError::value(
                            "Read ranges must be positive line numbers",
                        ));
                    };
                    if n < 1 {
                        return Err(ProjectError::value(
                            "Read ranges must be positive line numbers",
                        ));
                    }
                    n
                }
                None => 1,
            };
            let end = match ro.get("end_line") {
                Some(v) => {
                    let Some(n) = is_strict_int(v) else {
                        return Err(ProjectError::value(
                            "Read ranges must be positive line numbers",
                        ));
                    };
                    if n < 1 {
                        return Err(ProjectError::value(
                            "Read ranges must be positive line numbers",
                        ));
                    }
                    n
                }
                None => start,
            };
            if end < start {
                return Err(ProjectError::value("Read range is reversed"));
            }
            out.push(ro.get("path").cloned().unwrap_or(Value::Null));
        }
        return Ok(out);
    }
    if name == "write_file" {
        let obj = check_exact_fields(args, &["path", "content", "description", "append"])?;
        if !obj.get("content").is_some_and(Value::is_string)
            || obj.get("append").is_some_and(|v| !v.is_boolean())
        {
            return Err(ProjectError::value(
                "Scoped writes require literal text and a boolean append flag",
            ));
        }
        return Ok(vec![obj.get("path").cloned().unwrap_or(Value::Null)]);
    }
    let obj = check_exact_fields(args, &["description", "path", "edits", "atomic"])?;
    if obj.get("atomic").is_some_and(|v| !v.is_boolean()) {
        return Err(ProjectError::value(
            "Scoped edits require a boolean atomic flag",
        ));
    }
    let batch_path = obj.get("path");
    if let Some(bp) = batch_path {
        if !bp.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err(ProjectError::value(
                "A scoped batch path must be a nonempty string",
            ));
        }
    }
    let Some(edits) = obj.get("edits").and_then(Value::as_array) else {
        return Err(ProjectError::value(
            "Scoped edits require a nonempty explicit edit list",
        ));
    };
    if edits.is_empty() {
        return Err(ProjectError::value(
            "Scoped edits require a nonempty explicit edit list",
        ));
    }
    let mut targets = Vec::with_capacity(edits.len());
    for edit in edits {
        let eo = check_exact_fields(
            edit,
            &["path", "anchor", "content", "replace_all", "description"],
        )?;
        let anchor_ok = eo
            .get("anchor")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let content_ok = eo.get("content").is_some_and(Value::is_string);
        let ra_ok = eo.get("replace_all").is_none_or(Value::is_boolean);
        if !anchor_ok || !content_ok || !ra_ok {
            return Err(ProjectError::value(
                "Scoped edits require a literal anchor and content",
            ));
        }
        let edit_path = eo
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let target =
            edit_path.or_else(|| batch_path.and_then(Value::as_str).filter(|s| !s.is_empty()));
        let Some(t) = target.filter(|s| !s.trim().is_empty()) else {
            return Err(ProjectError::value(
                "Scoped edits require an explicit file per edit",
            ));
        };
        targets.push(Value::String(t.to_owned()));
    }
    Ok(targets)
}

/// Compose a dispatch profile's exact admitted tool set.
///
/// Python supplies the catalogs owned by other modules (the Coordinator role
/// ceiling, the scheduler family and swarm artifact names); this planner owns
/// the dispatch rules that add them, including the legacy execution-lane alias
/// and the checkpoint→submit pairing.
pub fn scope_granted_tools(
    profile: &Value,
    coordinator_catalog: &[String],
    scheduler_tools: &[String],
    artifact_tools: &[String],
    checkpoint_tool: &str,
    submit_tool: &str,
) -> Value {
    let mut tools: BTreeSet<String> = profile
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mode = profile.get("mode").and_then(Value::as_str).unwrap_or("");
    let mcp_servers: Vec<String> = if mode == "project" {
        let mut servers: Vec<String> = profile
            .get("mcpServers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        servers.sort();
        servers.dedup();
        servers
    } else {
        Vec::new()
    };
    if mode == "coordinator" {
        tools.extend(coordinator_catalog.iter().cloned());
    } else if mode == "project" {
        if tools.contains("execute_tools") || tools.contains("execute_program") {
            tools.insert("execute".to_owned());
        }
        tools.extend(scheduler_tools.iter().cloned());
        if tools.contains(checkpoint_tool) {
            tools.insert(submit_tool.to_owned());
        }
    }
    if tools.contains("spawn_agents") {
        tools.extend(artifact_tools.iter().cloned());
    }
    json!({
        "tools": tools.into_iter().collect::<Vec<_>>(),
        "mcp_servers": mcp_servers,
    })
}

/// Decide a file-grant call's targets and prefix authority before any I/O.
///
/// `kind` tells the Python bridge which typed refusal to raise: `shape` is the
/// tool argument contract (`ToolContractError`), `value` a path value error,
/// and `grant` a `ToolAdmissionRefused`. The OS descriptor work stays in
/// Python; every path decision is made here.
pub fn scope_file_plan(profile: &Value, name: &str, args: &Value, remote_worktree: bool) -> Value {
    if remote_worktree {
        return json!({
            "ok": false,
            "kind": "grant",
            "error": "File dispatch cannot use a remote transport",
        });
    }
    let requested = match scope_paths(name, args) {
        Ok(paths) => paths,
        Err(error) => {
            return json!({"ok": false, "kind": "shape", "error": error.to_string()});
        }
    };
    let mut paths = Vec::with_capacity(requested.len());
    for raw in requested {
        match scope_relative(&raw, false) {
            Ok(clean) => paths.push(Value::String(clean)),
            Err(error) => {
                return json!({"ok": false, "kind": "value", "error": error.to_string()});
            }
        }
    }
    let read_prefixes: Vec<Value> = profile
        .get("readPaths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let write_prefixes: Vec<Value> = profile
        .get("writePaths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for path in &paths {
        if !scope_relative_allowed(path, &read_prefixes, false)
            || (name != "read_files" && !scope_relative_allowed(path, &write_prefixes, false))
        {
            return json!({
                "ok": false,
                "kind": "grant",
                "error": "File target is outside its accepted read/write prefixes",
            });
        }
    }
    json!({"ok": true, "paths": paths})
}

/// Recheck one target against a `FileScope`'s exact paths and prefixes.
pub fn scope_file_target_check(
    path: &Value,
    paths: &[Value],
    read_prefixes: &[Value],
    write_prefixes: &[Value],
    tool: &str,
    write: bool,
) -> Value {
    let clean = match scope_relative(path, false) {
        Ok(clean) => clean,
        Err(error) => {
            return json!({"ok": false, "error": error.to_string()});
        }
    };
    let exact = paths.iter().any(|p| p.as_str() == Some(clean.as_str()));
    let read_ok = scope_relative_allowed(&Value::String(clean.clone()), read_prefixes, false);
    let write_ok = !write
        || (tool != "read_files"
            && scope_relative_allowed(&Value::String(clean.clone()), write_prefixes, false));
    if !exact || !read_ok || !write_ok {
        return json!({
            "ok": false,
            "error": "Target is outside the exact admitted tool/path prefixes",
        });
    }
    json!({"ok": true, "path": clean})
}

// ═══════════════════════════════════════════════════════════════════
//  Dependencies (`dependencies`)
// ═══════════════════════════════════════════════════════════════════

pub fn dep_check_graph(assignments: &[Value], limit: usize, selected: bool) -> ProjectResult<()> {
    if assignments.len() > limit {
        return Err(ProjectError::ProjectDispatch(
            "Dependency graph capacity exceeded".into(),
        ));
    }
    let loaded: Option<HashSet<&str>> = if selected {
        Some(
            assignments
                .iter()
                .filter_map(|r| r.get("id").and_then(Value::as_str))
                .collect(),
        )
    } else {
        None
    };
    let mut earlier: HashMap<&str, &Value> = HashMap::new();
    for row in assignments {
        let refs = row
            .get("request")
            .and_then(|r| r.get("dependencies"))
            .and_then(Value::as_array);
        if let Some(references) = refs {
            let mut seen_ids: HashSet<&str> = HashSet::new();
            for r in references {
                let aid = r.get("assignmentId").and_then(Value::as_str).unwrap_or("");
                if !seen_ids.insert(aid) {
                    return Err(ProjectError::ProjectDispatch(
                        "Duplicate dependency identity".into(),
                    ));
                }
            }
            for r in references {
                let aid = r.get("assignmentId").and_then(Value::as_str).unwrap_or("");
                if let Some(ref lset) = loaded {
                    if !lset.contains(aid) {
                        continue;
                    }
                }
                let Some(pred) = earlier.get(aid).copied() else {
                    return Err(ProjectError::ProjectDispatch(
                        "Dependency must be an earlier same owner/project/tenant assignment".into(),
                    ));
                };
                let same_owner = pred.get("grant").and_then(|g| g.get("owner"))
                    == row.get("grant").and_then(|g| g.get("owner"));
                let same_tenant = pred.get("grant").and_then(|g| g.get("tenant"))
                    == row.get("grant").and_then(|g| g.get("tenant"));
                let same_proj = pred.get("request").and_then(|q| q.get("projectPath"))
                    == row.get("request").and_then(|q| q.get("projectPath"));
                if !same_owner || !same_tenant || !same_proj {
                    return Err(ProjectError::ProjectDispatch(
                        "Dependency must be an earlier same owner/project/tenant assignment".into(),
                    ));
                }
                let files = matches!(
                    pred.get("request")
                        .and_then(|q| q.get("profile"))
                        .and_then(|p| p.get("mode"))
                        .and_then(Value::as_str),
                    Some("files" | "project")
                );
                let has_sha = r
                    .as_object()
                    .is_some_and(|m| m.contains_key("checkpointSha"));
                if files != has_sha {
                    return Err(ProjectError::ProjectDispatch(
                        "File dependency requires checkpointSha; consult forbids it".into(),
                    ));
                }
            }
        }
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            earlier.insert(id, row);
        }
    }
    Ok(())
}

pub fn dep_combine(results: &[(String, String)]) -> (String, String) {
    for status in ["invalid", "unknown", "waiting_review", "waiting_delivery"] {
        if let Some(found) = results.iter().find(|(s, _)| s == status) {
            return found.clone();
        }
    }
    ("ready".to_owned(), "ready".to_owned())
}

pub fn dep_reachable(
    assignments: &[Value],
    start_ids: &[String],
    limit: usize,
) -> ProjectResult<Vec<String>> {
    let mut deps_by_id: HashMap<&str, Vec<&str>> = HashMap::new();
    for row in assignments {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            let deps = row
                .get("request")
                .and_then(|r| r.get("dependencies"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|d| d.get("assignmentId").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            deps_by_id.insert(id, deps);
        }
    }
    let mut reachable: HashSet<String> = HashSet::new();
    let mut pending: Vec<String> = start_ids.to_vec();
    while let Some(id) = pending.pop() {
        if !reachable.insert(id.clone()) {
            continue;
        }
        if reachable.len() > limit {
            return Err(ProjectError::value("Dependency graph capacity exceeded"));
        }
        if let Some(deps) = deps_by_id.get(id.as_str()) {
            for dep in deps {
                pending.push((*dep).to_owned());
            }
        }
    }
    let ordered: Vec<String> = assignments
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .filter(|id| reachable.contains(*id))
        .map(str::to_owned)
        .collect();
    Ok(ordered)
}

// ═══════════════════════════════════════════════════════════════════
//  History & Pending Wakes (`history`, `pending_wakes`)
// ═══════════════════════════════════════════════════════════════════

pub fn hist_parse_cursor(cursor: &Value, prefix: &str) -> ProjectResult<Value> {
    if cursor.is_null() {
        return Ok(json!({"direction": "older", "after": "", "reverse": true}));
    }
    let Some(c) = cursor.as_str() else {
        return Err(ProjectError::ProjectDispatch(
            "Invalid history cursor".into(),
        ));
    };
    if c.is_empty() {
        return Ok(json!({"direction": "older", "after": "", "reverse": true}));
    }
    let Some((direction, after)) = c.split_once('/') else {
        return Err(ProjectError::ProjectDispatch(
            "History cursor differs from this owned project".into(),
        ));
    };
    let Some(number) = after.strip_prefix(prefix) else {
        return Err(ProjectError::ProjectDispatch(
            "History cursor differs from this owned project".into(),
        ));
    };
    if !matches!(direction, "older" | "newer")
        || number.len() != 20
        || !number.bytes().all(|b| b.is_ascii_digit())
        || number.parse::<u64>().unwrap_or(0) < 1
    {
        return Err(ProjectError::ProjectDispatch(
            "History cursor differs from this owned project".into(),
        ));
    }
    Ok(json!({
        "direction": direction,
        "after": after,
        "reverse": direction == "older",
    }))
}

pub fn hist_provenance(request: &Value, max_id_len: usize) -> ProjectResult<Value> {
    let Some(req_obj) = request.as_object() else {
        return Err(ProjectError::value("Invalid dispatch provenance"));
    };
    let profile = match req_obj.get("profile") {
        None => None,
        Some(v) => Some(
            v.as_object()
                .ok_or_else(|| ProjectError::value("Invalid dispatch provenance"))?,
        ),
    };
    if profile.and_then(|p| p.get("mode")).and_then(Value::as_str) == Some("coordinator") {
        return Ok(Value::Null);
    }
    let recipient = req_obj.get("recipientId").and_then(Value::as_str);
    let coordinator = req_obj.get("coordinatorId").and_then(Value::as_str);
    match (recipient, coordinator) {
        (Some(r), Some(c))
            if !r.is_empty()
                && r.chars().count() <= max_id_len
                && !c.is_empty()
                && c.chars().count() <= max_id_len =>
        {
            Ok(json!([r, c]))
        }
        _ => Err(ProjectError::value("Invalid dispatch provenance")),
    }
}

pub fn hist_page_cursors(keys: &[String], reverse: bool, after: &str, has_more: bool) -> Value {
    let older_available = if reverse { has_more } else { !after.is_empty() };
    let newer_available = if reverse { !after.is_empty() } else { has_more };
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return json!({
            "olderCursor": Value::Null,
            "rowOlderCursors": [],
            "newerCursor": if !after.is_empty() && reverse {
                Value::String(format!("newer/{after}"))
            } else {
                Value::Null
            },
        });
    };
    let row_older: Vec<String> = keys.iter().map(|k| format!("older/{k}")).collect();
    json!({
        "olderCursor": if older_available {
            Value::String(format!("older/{last}"))
        } else {
            Value::Null
        },
        "rowOlderCursors": row_older,
        "newerCursor": if newer_available {
            Value::String(format!("newer/{first}"))
        } else {
            Value::Null
        },
    })
}

pub fn wake_written_entries(changes: &[Value]) -> Option<Vec<String>> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for change in changes {
        let collection = change.get("collection").and_then(Value::as_str);
        let record = change
            .get("value")
            .and_then(|v| v.get("record"))
            .and_then(Value::as_object);
        match (collection, record) {
            (Some("assignments"), Some(rec)) => {
                let req = rec.get("request").and_then(Value::as_object)?;
                if let Some(del) = req.get("delegation").and_then(Value::as_object) {
                    if let Some(aid) = del.get("attemptId").and_then(Value::as_str) {
                        names.insert(format!("source:{aid}"));
                    }
                }
                if let Some(r) = req.get("recipientId").and_then(Value::as_str) {
                    names.insert(format!("recipient:{r}"));
                }
                if let Some(c) = req.get("coordinatorId").and_then(Value::as_str) {
                    names.insert(format!("recipient:{c}"));
                }
                if let Some(id) = rec.get("id").and_then(Value::as_str) {
                    names.insert(format!("dependents:{id}"));
                }
                if let Some(deps) = req.get("dependencies").and_then(Value::as_array) {
                    for d in deps {
                        if let Some(aid) = d.get("assignmentId").and_then(Value::as_str) {
                            names.insert(format!("dependents:{aid}"));
                        }
                    }
                }
                if let Some(rw) = req.get("reworkOf").and_then(Value::as_object) {
                    if let Some(aid) = rw.get("assignmentId").and_then(Value::as_str) {
                        names.insert(format!("dependents:{aid}"));
                    }
                }
            }
            (Some("settlements"), Some(rec)) => {
                let sid = rec.get("sourceAttemptId").and_then(Value::as_str)?;
                names.insert(format!("source:{sid}"));
            }
            (Some("requests"), Some(rec)) => {
                let accounts = rec.get("accounts").and_then(Value::as_array)?;
                for acc in accounts {
                    if let Some(aid) = acc.get("attemptId").and_then(Value::as_str) {
                        names.insert(format!("source:{aid}"));
                    }
                }
            }
            _ => return None,
        }
    }
    Some(names.into_iter().collect())
}

pub fn wake_key(owner: i64, project: &str) -> String {
    format!("{owner}:{}", sha256_hex(project.as_bytes()))
}

pub fn pd_svc_validate_publish_precheck(
    view: &Value,
    result_revision: &Value,
    expected_checkpoint_sha: Option<&str>,
) -> ProjectResult<bool> {
    let execution = view.get("execution").filter(|v| !v.is_null());
    let exec_ok = execution
        .map(|e| {
            e.get("status").and_then(Value::as_str) == Some("completed")
                && e.get("resultRevision") == Some(result_revision)
                && !e
                    .get("taskId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
        })
        .unwrap_or(false);
    if !exec_ok {
        return Err(ProjectError::value(
            "Publication requires the exact current completed executor result",
        ));
    }
    let delivery = view.get("delivery").filter(|v| !v.is_null());
    let del_ok = delivery
        .zip(expected_checkpoint_sha.filter(|s| !s.is_empty()))
        .map(|(d, sha)| d.get("checkpointSha").and_then(Value::as_str) == Some(sha))
        .unwrap_or(false);
    if !del_ok {
        return Err(ProjectError::value(
            "Publication checkpoint differs from the exact reviewed workspace",
        ));
    }
    Ok(true)
}

pub fn pd_svc_check_review_precheck(result: &Value, result_revision: &Value) -> ProjectResult<()> {
    let res = result.as_object();
    if res.is_none()
        || res.and_then(|r| r.get("status")).and_then(Value::as_str) != Some("completed")
        || res.and_then(|r| r.get("resultRevision")) != Some(result_revision)
    {
        return Err(ProjectError::value(
            "Review requires the current completed execution result",
        ));
    }
    Ok(())
}

pub fn pd_hist_legacy_page(
    assignments: &[Value],
    prefix: &str,
    after: &str,
    reverse: bool,
    page_rows: usize,
) -> Vec<Value> {
    let mut indexed: Vec<(String, Value)> = assignments
        .iter()
        .enumerate()
        .map(|(idx, row)| (format!("{prefix}{:020}", idx + 1), row.clone()))
        .filter(|(k, _)| {
            if after.is_empty() {
                true
            } else if reverse {
                k.as_str() < after
            } else {
                k.as_str() > after
            }
        })
        .collect();
    if reverse {
        indexed.sort_by(|a, b| b.0.cmp(&a.0));
    } else {
        indexed.sort_by(|a, b| a.0.cmp(&b.0));
    }
    indexed
        .into_iter()
        .take(page_rows + 1)
        .map(|(k, row)| json!({"key": k, "row": row}))
        .collect()
}

pub fn pd_sc_validate_attempt(
    revocation: &Value,
    attempt: &Value,
    owner: i64,
    owner_matches: bool,
) -> ProjectResult<bool> {
    let assoc = revocation.get("execution").unwrap_or(&Value::Null);
    if !attempt.is_object()
        || !owner_matches
        || attempt.get("attemptId") != assoc.get("attemptId")
        || attempt.get("turnId") != assoc.get("turnId")
        || attempt.get("conversationId") != revocation.get("recipientId")
    {
        return Err(ProjectError::project_dispatch(
            "Existing cancellation association is unavailable or changed",
        ));
    }
    let _ = owner;
    Ok(true)
}

pub fn pd_sc_build_view(change: &Value, evidence_by_recipient: &Map<String, Value>) -> Value {
    let revocations = change
        .get("revocations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let stop_confirmed = revocations.iter().all(|r| {
        matches!(
            r.get("cancellation")
                .and_then(|c| c.get("state"))
                .and_then(Value::as_str),
            Some("unbound" | "terminal")
        )
    });
    let mut notifs = change
        .get("notifications")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for n in &mut notifs {
        if let Some(obj) = n.as_object_mut() {
            let mut ev = Value::Null;
            if obj.get("state").and_then(Value::as_str) == Some("submitted") {
                if let Some(rid) = obj.get("recipientId").and_then(Value::as_str) {
                    if let Some(orig) = evidence_by_recipient.get(rid).and_then(Value::as_object) {
                        ev = json!({
                            "id": orig.get("id").cloned().unwrap_or(Value::Null),
                            "revision": orig.get("revision").cloned().unwrap_or(Value::Null),
                            "state": orig.get("state").cloned().unwrap_or(Value::Null),
                            "decision": orig.get("decision").cloned().unwrap_or(Value::Null),
                        });
                    }
                }
            }
            obj.insert("messageEvidence".into(), ev);
        }
    }
    json!({
        "changeId": change.get("changeId").cloned().unwrap_or(Value::Null),
        "request": change.get("request").cloned().unwrap_or(Value::Null),
        "createdAt": change.get("createdAt").cloned().unwrap_or(Value::Null),
        "revocations": revocations,
        "notifications": notifs,
        "authorityRevoked": true,
        "stopConfirmed": stop_confirmed,
    })
}

pub fn pd_sc_notification_body(change: &Value) -> Value {
    let cid = change.get("changeId").and_then(Value::as_str).unwrap_or("");
    let req = change.get("request").unwrap_or(&Value::Null);
    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
    let note = req.get("note").and_then(Value::as_str).unwrap_or("");
    json!({
        "kind": "steer",
        "idempotency_key": format!("scope-change:{cid}"),
        "content": format!(
            "Scope change {cid} ({kind}). Pinned existing grants were revoked; \
             this passive notice grants no execution authority.\n{note}"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_acc_judged_and_counts() {
        let checks = vec!["check a".to_owned(), "check b".to_owned()];
        let res = vec![
            json!({"check": 2, "verdict": "met"}),
            json!({"check": 1, "verdict": "unknown"}),
        ];
        let judged = acc_judged(&checks, "accept", &res).unwrap();
        assert_eq!(judged[0]["check"], 1);
        assert_eq!(
            acc_counts(2, &judged),
            json!({"met": 1, "unmet": 0, "unknown": 1})
        );
    }

    #[test]
    fn test_scope_relative_and_allowed() {
        assert_eq!(
            scope_relative(&json!("lib/foo.py"), false).unwrap(),
            "lib/foo.py"
        );
        let runtime_err = scope_relative(&json!("data/db.sqlite"), true)
            .expect_err("root runtime tree must be refused");
        assert!(
            matches!(runtime_err, ProjectError::Value(ref msg) if msg.contains("runtime tree 'data/'")),
            "unexpected error: {runtime_err:?}"
        );
        let build_err = scope_relative(&json!("pkg/target/out.py"), false)
            .expect_err("build output tree without project grant must be refused");
        assert!(
            matches!(build_err, ProjectError::Value(ref msg) if msg.contains("target")),
            "unexpected error: {build_err:?}"
        );
        assert_eq!(
            scope_relative(&json!("pkg/target/out.py"), true).unwrap(),
            "pkg/target/out.py"
        );
        assert!(scope_relative_allowed(
            &json!("lib/a/b.py"),
            &[json!("lib/a")],
            false
        ));
        assert!(!scope_relative_allowed(
            &json!("lib/ab.py"),
            &[json!("lib/a")],
            false
        ));
    }

    #[test]
    fn test_canonical_py_default_json() {
        let v = json!([3, {"b": 1, "a": "café"}]);
        assert_eq!(
            canonical_py_default_json(&v),
            r#"[3, {"a": "caf\u00e9", "b": 1}]"#
        );
    }

    #[test]
    fn test_scope_granted_tools_composition() {
        let project = json!({
            "mode": "project",
            "tools": ["execute_tools", "integration_checkpoint", "spawn_agents"],
            "mcpServers": ["docs", "docs"],
        });
        let out = scope_granted_tools(
            &project,
            &[],
            &["schedule_create".to_owned()],
            &["artifact_put".to_owned()],
            "integration_checkpoint",
            "integration_submit",
        );
        let tools: HashSet<&str> = out["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(tools.contains("execute"));
        assert!(tools.contains("schedule_create"));
        assert!(tools.contains("integration_submit"));
        assert!(tools.contains("artifact_put"));
        assert_eq!(out["mcp_servers"], json!(["docs"]));

        let coordinator = json!({"mode": "coordinator", "tools": ["ask_human"]});
        let out = scope_granted_tools(
            &coordinator,
            &["poll".to_owned(), "delegate_project_work".to_owned()],
            &[],
            &[],
            "integration_checkpoint",
            "integration_submit",
        );
        let tools: HashSet<&str> = out["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(tools.contains("poll"));
        assert!(tools.contains("delegate_project_work"));
        assert!(!tools.contains("integration_submit"));
    }

    #[test]
    fn test_scope_file_plan_and_target() {
        let profile = json!({
            "mode": "files",
            "tools": ["read_files", "write_file"],
            "readPaths": ["lib"],
            "writePaths": ["lib/out"],
        });
        let plan = scope_file_plan(&profile, "read_files", &json!({"path": "lib/a.py"}), false);
        assert_eq!(plan["ok"], true);
        assert_eq!(plan["paths"], json!(["lib/a.py"]));

        let disallowed = scope_file_plan(
            &profile,
            "read_files",
            &json!({"path": "tests/a.py"}),
            false,
        );
        assert_eq!(disallowed["ok"], false);
        assert_eq!(disallowed["kind"], "grant");

        let shape = scope_file_plan(
            &profile,
            "read_files",
            &json!({"path": "lib/a.py", "reads": "lib/b.py"}),
            false,
        );
        assert_eq!(shape["kind"], "shape");

        let remote = scope_file_plan(&profile, "read_files", &json!({"path": "lib/a.py"}), true);
        assert_eq!(remote["kind"], "grant");
        assert!(remote["error"]
            .as_str()
            .unwrap()
            .contains("remote transport"));

        let allowed = scope_file_target_check(
            &json!("lib/out/x.py"),
            &[json!("lib/out/x.py")],
            &[json!("lib")],
            &[json!("lib/out")],
            "write_file",
            true,
        );
        assert_eq!(allowed["ok"], true);
        let read_tool_writes = scope_file_target_check(
            &json!("lib/out/x.py"),
            &[json!("lib/out/x.py")],
            &[json!("lib")],
            &[json!("lib/out")],
            "read_files",
            true,
        );
        assert_eq!(read_tool_writes["ok"], false);
    }
}
