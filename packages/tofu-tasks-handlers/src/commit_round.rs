//! Pure-Rust commit-round file derivation and net unified-diff builder
//! (`lib/tasks_pkg/commit_round/`).

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::segments::is_truthy;

/// Build deduplicated local scan root list: `[project_path] + project_paths[1:]`,
/// excluding `remote:` pseudo-paths, plus absolute runtime/live roots.
pub fn collect_scan_roots(
    project_path: Option<&str>,
    project_paths: &[String],
    runtime_roots: &[String],
    live_modified_files: &[Value],
) -> (Vec<String>, Vec<String>) {
    let mut scan_roots: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(p) = project_path.filter(|s| !s.is_empty() && !s.starts_with("remote:")) {
        seen.insert(p.to_string());
        scan_roots.push(p.to_string());
    }
    for p in project_paths.iter().skip(1) {
        if !p.is_empty() && !p.starts_with("remote:") && seen.insert(p.clone()) {
            scan_roots.push(p.clone());
        }
    }
    let configured_roots = scan_roots.clone();

    for root in runtime_roots {
        if Path::new(root).is_absolute() && seen.insert(root.clone()) {
            scan_roots.push(root.clone());
        }
    }
    for row in live_modified_files {
        let Some(ro) = row.as_object() else {
            continue;
        };
        if is_truthy(ro.get("changeId"))
            && ro.get("source").and_then(Value::as_str) == Some("local")
        {
            if let Some(rp) = ro.get("rootPath").and_then(Value::as_str) {
                if Path::new(rp).is_absolute() && seen.insert(rp.to_string()) {
                    scan_roots.push(rp.to_string());
                }
            }
        }
    }
    (scan_roots, configured_roots)
}

/// Filter root modifications for a task (taskId match or timestamp fallback).
/// Returns `(own_mods, used_ts_fallback)`.
pub fn filter_own_mods(
    root_mods: &[Value],
    task_id: Option<&str>,
    task_start: f64,
    is_configured_root: bool,
    recover_conversation_journal: bool,
    has_conv_id: bool,
) -> (Vec<Value>, bool) {
    let task_id_empty = task_id.is_none_or(str::is_empty);
    let own: Vec<Value> = if task_id_empty {
        Vec::new()
    } else {
        root_mods
            .iter()
            .filter(|m| m.get("taskId").and_then(Value::as_str) == task_id)
            .cloned()
            .collect()
    };
    if !own.is_empty() || !is_configured_root {
        return (own, false);
    }
    let recover_prior = recover_conversation_journal && task_id_empty && has_conv_id;
    let fallback: Vec<Value> = root_mods
        .iter()
        .filter(|m| {
            (!is_truthy(m.get("taskId")) || recover_prior)
                && task_start > 0.0
                && m.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0) >= task_start
        })
        .cloned()
        .collect();
    let used = !fallback.is_empty();
    (fallback, used)
}

/// Extract canonical identity tuple of a file-change entry (matching `file_change_identity`).
pub fn file_change_identity_key(entry: &Value) -> (String, String, String, String, String) {
    let Some(eo) = entry.as_object() else {
        return (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        );
    };
    let source = eo
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("local")
        .to_string();
    let root_path = eo
        .get("rootPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let root = eo
        .get("root")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mcp_server = eo
        .get("mcpServer")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let project_id = eo
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let path = eo
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if source == "overleaf" {
        (source, mcp_server, project_id, String::new(), path)
    } else {
        let scope = if !root_path.is_empty() {
            root_path
        } else {
            root
        };
        (source, scope, String::new(), String::new(), path)
    }
}

pub fn merge_live_file_entry(files: &[Value], entry: &Value) -> Vec<Value> {
    let key = file_change_identity_key(entry);
    let mut merged = Vec::with_capacity(files.len() + 1);
    let mut replaced = false;
    for item in files {
        if !item.is_object() {
            continue;
        }
        if file_change_identity_key(item) == key {
            if !replaced {
                merged.push(entry.clone());
                replaced = true;
            }
            continue;
        }
        merged.push(item.clone());
    }
    if !replaced {
        merged.push(entry.clone());
    }
    merged
}

/// Classify journal mods into deduplicated file_list entries and merge external rows.
/// `existing_on_disk` maps `(base_or_primary, path)` -> bool when `run_command` needs existence check.
pub fn classify_turn_mods_to_file_list(
    turn_mods: &[Value],
    external: &[Value],
    project_path: &str,
    existing_paths: &HashMap<String, bool>,
) -> Vec<Value> {
    if turn_mods.is_empty() {
        return external.to_vec();
    }
    let mut order: Vec<(String, String)> = Vec::new();
    let mut seen: HashMap<(String, String), Map<String, Value>> = HashMap::new();

    for m in turn_mods {
        let Some(mo) = m.as_object() else {
            continue;
        };
        let p = mo
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let t = mo.get("type").and_then(Value::as_str).unwrap_or("");
        let root_name = mo
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let existed = mo.get("existed").and_then(Value::as_bool).unwrap_or(true);
        let action = match t {
            "write_file" => {
                if !existed {
                    "created".to_string()
                } else {
                    "written".to_string()
                }
            }
            "apply_diff" | "apply_diffs" => "patched".to_string(),
            "insert_content" | "insert_contents" => "inserted".to_string(),
            "run_command" => {
                if let Some(a) = mo.get("action").and_then(Value::as_str) {
                    if matches!(a, "created" | "deleted" | "modified") {
                        a.to_string()
                    } else {
                        classify_run_command_action(mo, &p, project_path, existed, existing_paths)
                    }
                } else {
                    classify_run_command_action(mo, &p, project_path, existed, existing_paths)
                }
            }
            other => other.to_string(),
        };

        let base_path = mo.get("basePath").and_then(Value::as_str).unwrap_or("");
        let key_scope = if !base_path.is_empty() {
            base_path.to_string()
        } else {
            root_name.clone()
        };
        let key = (key_scope, p.clone());
        if !seen.contains_key(&key) {
            order.push(key.clone());
        }
        let mut info = Map::new();
        info.insert("path".to_string(), Value::String(p));
        info.insert("action".to_string(), Value::String(action));
        if let Some(cid) = mo.get("changeId").filter(|v| is_truthy(Some(*v))) {
            info.insert("changeId".to_string(), cid.clone());
            info.insert("source".to_string(), Value::String("local".to_string()));
            if !base_path.is_empty() {
                info.insert("rootPath".to_string(), Value::String(base_path.to_string()));
            }
        }
        if mo.get("undoAvailable") == Some(&Value::Bool(false)) {
            info.insert("undoAvailable".to_string(), Value::Bool(false));
        }
        if !root_name.is_empty() {
            info.insert("root".to_string(), Value::String(root_name));
        }
        seen.insert(key, info);
    }

    let mut file_list: Vec<Value> = order
        .into_iter()
        .filter_map(|k| seen.remove(&k).map(Value::Object))
        .collect();
    for entry in external {
        file_list = merge_live_file_entry(&file_list, entry);
    }
    file_list
}

fn classify_run_command_action(
    mo: &Map<String, Value>,
    p: &str,
    project_path: &str,
    existed: bool,
    existing_paths: &HashMap<String, bool>,
) -> String {
    if !existed {
        return "created".to_string();
    }
    if mo.contains_key("originalContent") {
        let base = mo
            .get("basePath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(project_path);
        let abs_p = if Path::new(p).is_absolute() || base.is_empty() {
            p.to_string()
        } else {
            Path::new(base).join(p).to_string_lossy().into_owned()
        };
        let exists = existing_paths
            .get(&abs_p)
            .copied()
            .unwrap_or_else(|| Path::new(&abs_p).exists());
        if !exists {
            return "deleted".to_string();
        }
    }
    "modified".to_string()
}

/// Myers/LCS unified diff with `context` lines (matching Python `difflib.unified_diff(..., lineterm='', n=3)`).
pub fn unified_diff_lines(old_lines: &[&str], new_lines: &[&str], context: usize) -> Vec<String> {
    // Compute LCS edit ops via DP on bounded inputs (caller already enforces max_file_chars=64_000).
    let ops = diff_ops(old_lines, new_lines);
    if ops.iter().all(|op| matches!(op, DiffOp::Equal(_, _))) {
        return Vec::new();
    }
    // Group into hunks separated by > 2*context equal lines.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < ops.len() {
        if matches!(ops[idx], DiffOp::Equal(_, _)) {
            idx += 1;
            continue;
        }
        let start = idx.saturating_sub(context);
        let mut end = idx;
        while end < ops.len() {
            if !matches!(ops[end], DiffOp::Equal(_, _)) {
                end += 1;
                continue;
            }
            // Count consecutive equals
            let eq_start = end;
            while end < ops.len() && matches!(ops[end], DiffOp::Equal(_, _)) {
                end += 1;
            }
            let eq_len = end - eq_start;
            if end < ops.len() && eq_len <= context * 2 {
                continue;
            } else {
                end = (eq_start + context).min(end);
                break;
            }
        }
        hunks.push((start, end));
        idx = end;
    }

    let mut out = vec!["--- ".to_string(), "+++ ".to_string()];
    for (h_start, h_end) in hunks {
        let mut old_start: Option<usize> = None;
        let mut new_start: Option<usize> = None;
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut body = Vec::new();
        for op in &ops[h_start..h_end] {
            match *op {
                DiffOp::Equal(oi, ni) => {
                    old_start.get_or_insert(oi + 1);
                    new_start.get_or_insert(ni + 1);
                    old_count += 1;
                    new_count += 1;
                    body.push(format!(" {}", old_lines[oi]));
                }
                DiffOp::Delete(oi, ni_before) => {
                    old_start.get_or_insert(oi + 1);
                    new_start.get_or_insert(ni_before);
                    old_count += 1;
                    body.push(format!("-{}", old_lines[oi]));
                }
                DiffOp::Insert(oi_before, ni) => {
                    old_start.get_or_insert(oi_before);
                    new_start.get_or_insert(ni + 1);
                    new_count += 1;
                    body.push(format!("+{}", new_lines[ni]));
                }
            }
        }
        let os = format_range(old_start.unwrap_or(0), old_count);
        let ns = format_range(new_start.unwrap_or(0), new_count);
        out.push(format!("@@ -{os} +{ns} @@"));
        out.extend(body);
    }
    out
}

fn format_range(start: usize, count: usize) -> String {
    if count == 0 {
        format!("{start},0")
    } else if count == 1 {
        format!("{start}")
    } else {
        format!("{start},{count}")
    }
}

#[derive(Debug, Clone, Copy)]
enum DiffOp {
    Equal(usize, usize),
    Delete(usize, usize),
    Insert(usize, usize),
}

fn diff_ops(a: &[&str], b: &[&str]) -> Vec<DiffOp> {
    // Strip common prefix and suffix for O(d) speed on typical edits.
    let mut prefix = 0usize;
    let min_len = a.len().min(b.len());
    while prefix < min_len && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (min_len - prefix) && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix] {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(a.len() + b.len());
    for i in 0..prefix {
        ops.push(DiffOp::Equal(i, i));
    }

    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];
    let n = mid_a.len();
    let m = mid_b.len();

    if n > 0 && m > 0 && n.saturating_mul(m) <= 2_000_000 {
        let cols = m + 1;
        let mut dp = vec![0u32; (n + 1) * cols];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * cols + j] = if mid_a[i] == mid_b[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < n && j < m {
            if mid_a[i] == mid_b[j] {
                ops.push(DiffOp::Equal(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(prefix + i, prefix + j));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(prefix + i, prefix + j));
                j += 1;
            }
        }
        while i < n {
            ops.push(DiffOp::Delete(prefix + i, prefix + j));
            i += 1;
        }
        while j < m {
            ops.push(DiffOp::Insert(prefix + i, prefix + j));
            j += 1;
        }
    } else {
        // Linear fallback for gigantic diffs
        for i in 0..n {
            ops.push(DiffOp::Delete(prefix + i, prefix));
        }
        for j in 0..m {
            ops.push(DiffOp::Insert(prefix + n, prefix + j));
        }
    }

    let a_suf_start = a.len() - suffix;
    let b_suf_start = b.len() - suffix;
    for k in 0..suffix {
        ops.push(DiffOp::Equal(a_suf_start + k, b_suf_start + k));
    }
    ops
}

/// Build the markdown turn-diff block from pre-decoded baseline/current file entries.
/// Each item in `entries` is: `{path, baseline, baseStatus, current, curStatus}`.
pub fn build_turn_diff_markdown(
    entries: &[Value],
    max_files: usize,
    max_file_chars: usize,
    max_diff_lines: usize,
    max_total_chars: usize,
) -> Value {
    let mut sections: Vec<String> = Vec::new();
    let mut total_added = 0usize;
    let mut total_removed = 0usize;
    let mut files_changed = 0usize;
    let mut files_omitted = 0usize;
    let mut spent = 0usize;

    for item in entries {
        let Some(io) = item.as_object() else {
            continue;
        };
        let path = io.get("path").and_then(Value::as_str).unwrap_or("");
        if path.is_empty() {
            continue;
        }
        let mut baseline = io.get("baseline").and_then(Value::as_str);
        let mut base_status = io.get("baseStatus").and_then(Value::as_str).unwrap_or("ok");
        let current = io.get("current").and_then(Value::as_str);
        let cur_status = io.get("curStatus").and_then(Value::as_str).unwrap_or("ok");

        if let Some(b) = baseline {
            if b.chars().count() > max_file_chars {
                baseline = None;
                base_status = "too_big";
            }
        }

        if base_status == "no_preimage" || cur_status == "binary" || base_status == "binary" {
            files_changed += 1;
            files_omitted += 1;
            continue;
        }
        if baseline.is_none() && cur_status == "missing" {
            continue;
        }
        if let (Some(b), Some(c)) = (baseline, current) {
            if b == c {
                continue;
            }
        }

        let action = if baseline.is_none() {
            "created"
        } else if cur_status == "missing" {
            "deleted"
        } else {
            "modified"
        };

        if sections.len() >= max_files
            || spent >= max_total_chars
            || cur_status == "too_big"
            || base_status == "too_big"
        {
            files_changed += 1;
            files_omitted += 1;
            continue;
        }

        files_changed += 1;
        let old_lines: Vec<&str> = baseline.unwrap_or("").lines().collect();
        let new_lines: Vec<&str> = current.unwrap_or("").lines().collect();
        let diff = unified_diff_lines(&old_lines, &new_lines, 3);
        let added = diff
            .iter()
            .filter(|ln| ln.starts_with('+') && !ln.starts_with("+++"))
            .count();
        let removed = diff
            .iter()
            .filter(|ln| ln.starts_with('-') && !ln.starts_with("---"))
            .count();
        total_added += added;
        total_removed += removed;

        let body = if diff.len() > max_diff_lines {
            let elided = diff.len() - max_diff_lines;
            format!(
                "{}\n… ({elided} more diff lines)",
                diff[..max_diff_lines].join("\n")
            )
        } else {
            diff.join("\n")
        };
        let header = match action {
            "modified" => format!("--- a/{path}\n+++ b/{path}"),
            "created" => format!("+++ b/{path} (new file)"),
            _ => format!("--- a/{path} (deleted)"),
        };
        let section =
            format!("**{path}** ({action}, +{added}/−{removed})\n```diff\n{header}\n{body}\n```");
        let sec_len = section.chars().count();
        if spent + sec_len > max_total_chars && !sections.is_empty() {
            files_omitted += 1;
            continue;
        }
        sections.push(section);
        spent += sec_len;
    }

    if files_changed == 0 {
        return json!({
            "block": Value::Null,
            "filesChanged": 0,
            "totalAdded": 0,
            "totalRemoved": 0,
            "filesOmitted": 0,
        });
    }

    let mut stats =
        format!("{files_changed} file(s) changed this turn: +{total_added}/−{total_removed}");
    if files_omitted > 0 {
        stats.push_str(&format!(
            " ({files_omitted} file(s) listed without diff — oversized/binary/over budget)"
        ));
    }
    let mut block = format!("### Files Modified This Turn (net diff)\n{stats}");
    if !sections.is_empty() {
        block.push_str("\n\n");
        block.push_str(&sections.join("\n\n"));
    }
    json!({
        "block": block,
        "filesChanged": files_changed,
        "totalAdded": total_added,
        "totalRemoved": total_removed,
        "filesOmitted": files_omitted,
    })
}

/// Extract remote/Overleaf external file entries carrying a truthy `changeId`.
pub fn extract_external_file_entries(live_files: &[Value]) -> Vec<Value> {
    live_files
        .iter()
        .filter_map(|row| {
            let ro = row.as_object()?;
            if !is_truthy(ro.get("changeId")) {
                return None;
            }
            let is_remote = ro
                .get("rootPath")
                .and_then(Value::as_str)
                .is_some_and(|rp| rp.starts_with("remote:"));
            let is_overleaf = ro.get("source").and_then(Value::as_str) == Some("overleaf");
            if is_remote || is_overleaf {
                Some(Value::Object(ro.clone()))
            } else {
                None
            }
        })
        .collect()
}

/// Classify a missed live file-change stamp probe for diagnostic logging.
pub fn classify_live_stamp_miss(probe: Option<&Value>, terminal_statuses: &[String]) -> Value {
    let registered = probe.is_some_and(Value::is_object);
    let raw_status = probe
        .and_then(Value::as_object)
        .and_then(|p| p.get("status"))
        .and_then(Value::as_str);
    let aborted = probe
        .and_then(Value::as_object)
        .and_then(|p| p.get("aborted"))
        .is_some_and(|v| is_truthy(Some(v)));
    let in_terminal = raw_status.is_some_and(|st| terminal_statuses.iter().any(|t| t == st));
    let expected_late = aborted || in_terminal;
    let status = match raw_status {
        Some(st) if st == "pending" || st == "running" || in_terminal => st,
        _ => "unknown",
    };
    json!({
        "registered": registered,
        "status": status,
        "aborted": aborted,
        "expected_late": expected_late,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_mods_and_merge() {
        let mods = vec![
            json!({"path": "a.py", "type": "write_file", "existed": false, "root": "app", "basePath": "/repo"}),
            json!({"path": "a.py", "type": "apply_diff", "root": "app", "basePath": "/repo"}),
            json!({"path": "b.py", "type": "insert_content", "root": "app", "basePath": "/repo"}),
        ];
        let out = classify_turn_mods_to_file_list(&mods, &[], "/repo", &HashMap::new());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["path"], "a.py");
        assert_eq!(out[0]["action"], "patched");
        assert_eq!(out[1]["action"], "inserted");
    }

    #[test]
    fn test_turn_diff_markdown() {
        let entries = vec![json!({
            "path": "src/main.rs",
            "baseline": "fn main() {\n    println!(\"old\");\n}\n",
            "baseStatus": "ok",
            "current": "fn main() {\n    println!(\"new\");\n}\n",
            "curStatus": "ok",
        })];
        let res = build_turn_diff_markdown(&entries, 6, 64_000, 60, 6_000);
        let block = res["block"].as_str().unwrap();
        assert!(block.contains("1 file(s) changed this turn: +1/−1"));
        assert!(block.contains("-    println!(\"old\");"));
        assert!(block.contains("+    println!(\"new\");"));
    }
}
