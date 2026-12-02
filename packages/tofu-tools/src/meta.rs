//! Tool result metadata builder for frontend UI display.
//!
//! Mirrors `lib/tools/meta.py` byte-for-byte.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::mcp_and_direct::MCP_TOOL_PREFIX;
use crate::result_envelope::tool_result_error_from_value;

const EXEC_ERROR_PREFIXES: &[&str] = &[
    "Error:",
    "❌",
    "MCP Error",
    "MCP tool error",
    "MCP server not connected",
];

const OUTSIDE_WORKSPACE_MARKER: &str = "outside every registered workspace root";

fn dir_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^  ([^/\n]+)/ \(\d").expect("valid regex"))
}

fn file_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^  ([^/\n]+[^/]) \((?:\d+L, )?\d").expect("valid regex"))
}

fn read_lines_range_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\(lines (\d+)-(\d+) of (\d+)\)").expect("valid regex"))
}

fn read_lines_total_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\((\d+) lines").expect("valid regex"))
}

fn search_match_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+) match").expect("valid regex"))
}

fn find_found_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\((\d+) found\)").expect("valid regex"))
}

fn applied_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:Applied|Completed) (\d+)/(\d+)").expect("valid regex"))
}

fn inserted_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:Inserted|Completed) (\d+)/(\d+)").expect("valid regex"))
}

fn receipt_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^\[(\d+)\] (OK|FAIL|SKIP)(?:[ \t]+([^\r\n]*))?$").expect("valid regex")
    })
}

fn exit_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[exit code: (-?\d+)\]\s*$").expect("valid regex"))
}

fn strip_exit_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n?\[exit code: -?\d+\]\s*$").expect("valid regex"))
}

fn strip_timed_out_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n?\[Command timed out\].*$").expect("valid regex"))
}

fn strip_interrupted_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n?\[Command interrupted by[^\n]*\].*$").expect("valid regex"))
}

fn slice_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn str_field<'a>(map: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn str_field_owned(map: &Map<String, Value>, key: &str, default: &str) -> String {
    match map.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => default.to_string(),
        Some(other) => other.to_string(),
    }
}

fn value_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn parse_namespaced_mcp_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix(MCP_TOOL_PREFIX)?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

fn stamp_execution_error(meta: &mut Map<String, Value>, tool_content: &str) {
    if meta.get("exitCode").is_some_and(|v| !v.is_null()) || value_truthy(meta.get("notRun")) {
        return;
    }
    let trimmed = tool_content.trim_start();
    if EXEC_ERROR_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        meta.insert("type".into(), Value::String("error".into()));
    }
}

fn stamp_outside_workspace(
    meta: &mut Map<String, Value>,
    summaries: &[Map<String, Value>],
    flagged: &[bool],
) {
    if !flagged.iter().any(|&f| f) || meta.contains_key("refusal") {
        return;
    }
    let mut paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (s, &flag) in summaries.iter().zip(flagged.iter()) {
        if flag {
            let p = str_field(s, "path", "?").to_string();
            if seen.insert(p.clone()) {
                paths.push(p);
            }
        }
    }
    meta.insert(
        "refusal".into(),
        json!({"kind": "outside_workspace", "paths": paths}),
    );
}

fn build_read_files(
    meta: &mut Map<String, Value>,
    fn_args: &Map<String, Value>,
    tool_content: &str,
    path: &str,
) {
    let reads_val = fn_args.get("reads");
    let reads: Vec<Value> = match reads_val {
        None | Some(Value::Null) if fn_args.contains_key("path") => {
            vec![Value::Object(fn_args.clone())]
        }
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    };
    let n_files = if reads.is_empty() { 1 } else { reads.len() };
    if n_files <= 1 {
        let p = reads
            .first()
            .and_then(Value::as_object)
            .and_then(|o| o.get("path"))
            .and_then(Value::as_str)
            .unwrap_or(path);
        let head = slice_chars(tool_content, 200);
        if let Some(caps) = read_lines_range_re().captures(head) {
            let g1 = &caps[1];
            let g2 = &caps[2];
            let g3 = &caps[3];
            meta.insert(
                "snippet".into(),
                Value::String(format!("{p}  L{g1}-{g2} of {g3}")),
            );
            meta.insert("badge".into(), Value::String(format!("L{g1}-{g2}")));
        } else {
            let total = read_lines_total_re()
                .captures(head)
                .map(|c| c[1].to_string())
                .unwrap_or_else(|| "?".to_string());
            meta.insert(
                "snippet".into(),
                Value::String(format!("{p}  {total} lines")),
            );
            meta.insert("badge".into(), Value::String(format!("{total}L")));
        }
        return;
    }

    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for r in &reads {
        let Some(rm) = r.as_object() else {
            continue;
        };
        let p = str_field_owned(rm, "path", "?");
        if !groups.contains_key(&p) {
            order.push(p.clone());
            groups.insert(p.clone(), Vec::new());
        }
        let sl = rm.get("start_line").filter(|v| value_truthy(Some(*v)));
        let el = rm.get("end_line").filter(|v| value_truthy(Some(*v)));
        if let (Some(s), Some(e)) = (sl, el) {
            groups.get_mut(&p).unwrap().push(format!("L{s}-{e}"));
        } else if let Some(s) = sl {
            groups.get_mut(&p).unwrap().push(format!("L{s}+"));
        }
    }
    let n_unique = order.len();
    let basenames: Vec<String> = order
        .iter()
        .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
        .collect();
    let mut seen_counts: HashMap<&str, usize> = HashMap::new();
    for b in &basenames {
        *seen_counts.entry(b.as_str()).or_insert(0) += 1;
    }
    let dupes: HashSet<&str> = seen_counts
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(b, _)| b)
        .collect();
    let mut parts_list: Vec<String> = Vec::new();
    for (p, b) in order.iter().take(4).zip(basenames.iter()) {
        let name = if dupes.contains(b.as_str()) {
            p.as_str()
        } else {
            b.as_str()
        };
        let ranges = &groups[p];
        if ranges.is_empty() {
            parts_list.push(name.to_string());
        } else {
            parts_list.push(format!("{name} {}", ranges.join(", ")));
        }
    }
    let suffix = if n_unique > 4 {
        format!(" +{} more", n_unique - 4)
    } else {
        String::new()
    };
    let plural = if n_unique > 1 { "s" } else { "" };
    meta.insert(
        "snippet".into(),
        Value::String(format!(
            "{n_unique} file{plural}: {}{suffix}",
            parts_list.join("; ")
        )),
    );
    meta.insert(
        "badge".into(),
        Value::String(format!("{n_unique} file{plural}")),
    );
}

fn build_search_files(
    meta: &mut Map<String, Value>,
    fn_args: &Map<String, Value>,
    tool_content: &str,
) {
    if let Some(Value::Array(searches)) = fn_args.get("searches") {
        if !searches.is_empty() {
            let mut total_matches: i64 = 0;
            for caps in search_match_re().captures_iter(tool_content) {
                if let Ok(n) = caps[1].parse::<i64>() {
                    total_matches += n;
                }
            }
            let n_searches = searches.len();
            let pats: Vec<String> = searches
                .iter()
                .take(3)
                .filter_map(Value::as_object)
                .map(|s| {
                    let pat = str_field_owned(s, "pattern", "?");
                    slice_chars(&pat, 20).to_string()
                })
                .collect();
            let suffix = if n_searches > 3 {
                format!(" +{} more", n_searches - 3)
            } else {
                String::new()
            };
            meta.insert(
                "snippet".into(),
                Value::String(format!(
                    "{n_searches} searches: /{}/{suffix} → {total_matches} total matches",
                    pats.join("; /")
                )),
            );
            meta.insert(
                "badge".into(),
                Value::String(format!("{n_searches} searches")),
            );
            return;
        }
    }
    let pattern = str_field_owned(fn_args, "pattern", "");
    let include = str_field_owned(fn_args, "include", "");
    let search_path = str_field_owned(fn_args, "path", "");
    let head = slice_chars(tool_content, 200);
    let n = search_match_re()
        .captures(head)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "0".to_string());
    let mut snippet = format!("/{pattern}/");
    if !include.is_empty() {
        snippet.push_str(&format!(" in {include}"));
    }
    if !search_path.is_empty() {
        snippet.push_str(&format!(" path={search_path}"));
    }
    snippet.push_str(&format!("  → {n} matches"));
    meta.insert("snippet".into(), Value::String(snippet));
    meta.insert("badge".into(), Value::String(format!("{n} matches")));
}

fn build_list_dir(meta: &mut Map<String, Value>, tool_content: &str, path: &str) {
    let nd = dir_line_re().find_iter(tool_content).count();
    let nf = file_line_re().find_iter(tool_content).count();
    let display_path = if path.is_empty() { "." } else { path };
    meta.insert(
        "snippet".into(),
        Value::String(format!("{display_path}  {nd} dirs, {nf} files")),
    );
    meta.insert("badge".into(), Value::String(format!("{} items", nd + nf)));
}

fn build_find_files(
    meta: &mut Map<String, Value>,
    fn_args: &Map<String, Value>,
    tool_content: &str,
) {
    if let Some(Value::Array(searches)) = fn_args.get("searches") {
        if !searches.is_empty() {
            let mut total_found: i64 = 0;
            for caps in find_found_re().captures_iter(tool_content) {
                if let Ok(n) = caps[1].parse::<i64>() {
                    total_found += n;
                }
            }
            let n_searches = searches.len();
            let pats: Vec<String> = searches
                .iter()
                .take(3)
                .filter_map(Value::as_object)
                .map(|s| str_field_owned(s, "pattern", "?"))
                .collect();
            let suffix = if n_searches > 3 {
                format!(" +{} more", n_searches - 3)
            } else {
                String::new()
            };
            meta.insert(
                "snippet".into(),
                Value::String(format!(
                    "{n_searches} finds: {}{suffix} → {total_found} total found",
                    pats.join(", ")
                )),
            );
            meta.insert("badge".into(), Value::String(format!("{n_searches} finds")));
            return;
        }
    }
    let pattern = str_field_owned(fn_args, "pattern", "");
    let head = slice_chars(tool_content, 200);
    let n = find_found_re()
        .captures(head)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "0".to_string());
    meta.insert(
        "snippet".into(),
        Value::String(format!("{pattern}  → {n} found")),
    );
    meta.insert("badge".into(), Value::String(format!("{n} found")));
}

fn build_write_file(
    meta: &mut Map<String, Value>,
    fn_args: &Map<String, Value>,
    tool_content: &str,
    path: &str,
) {
    let desc = str_field_owned(fn_args, "description", "");
    let low = tool_content.to_lowercase();
    let ok = low.starts_with("file created") || low.starts_with("file updated");
    let snippet = if desc.is_empty() {
        path.to_string()
    } else {
        format!("{path}  {desc}")
    };
    meta.insert("snippet".into(), Value::String(snippet));
    let badge = if ok && low.contains("created") {
        "created"
    } else if ok {
        "updated"
    } else {
        "failed"
    };
    meta.insert("badge".into(), Value::String(badge.into()));
    meta.insert("writeOk".into(), Value::Bool(ok));
}

fn build_apply_diff(
    meta: &mut Map<String, Value>,
    fn_name: &str,
    fn_args: &Map<String, Value>,
    tool_content: &str,
    path: &str,
) {
    if let Some(Value::Array(edits)) = fn_args.get("edits") {
        if !edits.is_empty() {
            let batch_path = if fn_name == "edit_file" {
                fn_args
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            let mut paths: Vec<String> = Vec::new();
            let mut seen_paths: HashSet<String> = HashSet::new();
            for e in edits {
                if let Some(em) = e.as_object() {
                    let p = em
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or(batch_path)
                        .unwrap_or("?")
                        .to_string();
                    if seen_paths.insert(p.clone()) {
                        paths.push(p);
                    }
                }
            }
            let head = slice_chars(tool_content, 200);
            let m = applied_header_re().captures(head);
            let ok_n = m
                .as_ref()
                .map(|c| c[1].to_string())
                .unwrap_or_else(|| "?".to_string());
            let total_n = m
                .as_ref()
                .map(|c| c[2].to_string())
                .unwrap_or_else(|| edits.len().to_string());
            let desc = str_field_owned(fn_args, "description", "");
            let plural = if paths.len() > 1 { "s" } else { "" };
            let mut snippet = format!("{} file{plural}, {ok_n}/{total_n} edits", paths.len());
            if !desc.is_empty() {
                snippet.push_str(&format!("  {desc}"));
            }
            meta.insert("snippet".into(), Value::String(snippet));
            if m.is_none() {
                meta.insert("badge".into(), Value::String("failed".into()));
            }
            let mut receipts: HashMap<usize, (String, String)> = HashMap::new();
            let mut duplicate_indexes: HashSet<usize> = HashSet::new();
            for caps in receipt_line_re().captures_iter(tool_content) {
                if let Ok(idx) = caps[1].parse::<usize>() {
                    if receipts.contains_key(&idx) {
                        duplicate_indexes.insert(idx);
                    }
                    let kind = caps[2].to_string();
                    let detail = caps
                        .get(3)
                        .map(|g| g.as_str().to_string())
                        .unwrap_or_default();
                    receipts.insert(idx, (kind, detail));
                }
            }
            let mut summaries: Vec<Map<String, Value>> = Vec::new();
            let mut outside_flags: Vec<bool> = Vec::new();
            for (i, edit) in edits.iter().enumerate() {
                let Some(em) = edit.as_object() else {
                    continue;
                };
                let mut status = "fail";
                let mut detail = String::new();
                let mut outside = false;
                let mut skipped = false;
                let receipt = if m.is_some() {
                    receipts.get(&(i + 1))
                } else {
                    None
                };
                if duplicate_indexes.contains(&(i + 1)) {
                    detail = "Conflicting edit receipts; application status is unknown.".into();
                } else if let Some((kind, raw_detail)) = receipt {
                    detail = raw_detail.trim().trim_start_matches([':', ' ']).to_string();
                    status = if kind == "OK" { "ok" } else { "fail" };
                    outside = kind == "FAIL" && detail.contains(OUTSIDE_WORKSPACE_MARKER);
                    skipped = kind == "SKIP";
                }
                let edit_path = em
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or(batch_path)
                    .unwrap_or("?");
                let mut summary = Map::new();
                summary.insert("path".into(), Value::String(edit_path.into()));
                summary.insert(
                    "description".into(),
                    em.get("description")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                );
                summary.insert("status".into(), Value::String(status.into()));
                summary.insert(
                    "detail".into(),
                    Value::String(slice_chars(&detail, 400).to_string()),
                );
                if outside {
                    summary.insert("outsideWorkspace".into(), Value::Bool(true));
                }
                if skipped {
                    summary.insert("skipped".into(), Value::Bool(true));
                }
                summaries.push(summary);
                outside_flags.push(outside);
            }
            let write_ok = m.is_some()
                && ok_n == total_n
                && total_n == edits.len().to_string()
                && summaries.len() == edits.len()
                && summaries
                    .iter()
                    .all(|s| s.get("status").and_then(Value::as_str) == Some("ok"));
            meta.insert("writeOk".into(), Value::Bool(write_ok));
            stamp_outside_workspace(meta, &summaries, &outside_flags);
            meta.insert(
                "editSummaries".into(),
                Value::Array(summaries.into_iter().map(Value::Object).collect()),
            );
            return;
        }
    }
    let desc = str_field_owned(fn_args, "description", "");
    let ok = tool_content.to_lowercase().starts_with("applied diff");
    let snippet = if desc.is_empty() {
        path.to_string()
    } else {
        format!("{path}  {desc}")
    };
    meta.insert("snippet".into(), Value::String(snippet));
    meta.insert(
        "badge".into(),
        Value::String((if ok { "patched" } else { "failed" }).into()),
    );
    meta.insert("writeOk".into(), Value::Bool(ok));
}

fn build_edit_file(
    meta: &mut Map<String, Value>,
    fn_name: &str,
    fn_args: &Map<String, Value>,
    tool_content: &str,
    path: &str,
) {
    build_apply_diff(meta, fn_name, fn_args, tool_content, path);
    let Some(Value::Array(edits)) = fn_args.get("edits") else {
        return;
    };
    let valid_edits: Vec<&Map<String, Value>> = edits.iter().filter_map(Value::as_object).collect();
    let operations: Vec<Value> = valid_edits
        .iter()
        .map(|e| {
            e.get("operation")
                .cloned()
                .unwrap_or_else(|| Value::String("replace".into()))
        })
        .collect();
    meta.insert("editOperations".into(), Value::Array(operations.clone()));
    if let Some(Value::Array(summaries)) = meta.get_mut("editSummaries") {
        for (summary, op) in summaries.iter_mut().zip(operations) {
            if let Some(sm) = summary.as_object_mut() {
                sm.insert("operation".into(), op);
            }
        }
    }
}

pub fn classify_not_run_badge(reason: &str) -> &'static str {
    let low = reason.to_lowercase();
    if low.contains("read-only workspace root") || low.contains("read-only") {
        return "read-only";
    }
    if low.contains("blocked for safety") || low.contains("dangerous") {
        return "blocked";
    }
    if low.contains("aborted by user") {
        return "aborted";
    }
    if low.starts_with("task interrupted by") {
        return "interrupted";
    }
    if low.contains("pre-execution hook") {
        return "blocked";
    }
    if low.contains("no project path") {
        return "no project";
    }
    if low.contains("empty command") {
        return "empty";
    }
    if low.starts_with("error starting command") || low.contains("error executing command") {
        return "start failed";
    }
    "not run"
}

fn build_run_command(
    meta: &mut Map<String, Value>,
    fn_args: &Map<String, Value>,
    tool_content: &str,
) {
    let cmd = str_field_owned(fn_args, "command", "");
    let m = exit_code_re().captures(tool_content);
    let exit_code = m
        .as_ref()
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "?".to_string());
    let timed_out = tool_content.contains("[Command timed out]");
    let backgrounded = tool_content.contains("[Command moved to background:");
    let interrupted = tool_content.contains("[Command interrupted by");

    let prefix = format!("$ {cmd}\n");
    let raw_output = if let Some(rest) = tool_content.strip_prefix(&prefix) {
        rest
    } else if let Some((_, rest)) = tool_content.split_once('\n') {
        rest
    } else {
        ""
    };
    let out1 = strip_exit_code_re().replace(raw_output, "");
    let out2 = strip_timed_out_re().replace(out1.trim(), "");
    let output_text = strip_interrupted_re()
        .replace(out2.trim(), "")
        .trim()
        .to_string();

    meta.insert("command".into(), Value::String(cmd.clone()));
    meta.insert(
        "description".into(),
        fn_args
            .get("description")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    meta.insert("timedOut".into(), Value::Bool(timed_out));
    meta.insert("interrupted".into(), Value::Bool(interrupted));

    let cmd_preview = format!("$ {}", slice_chars(&cmd, 120));
    let not_run = m.is_none() && !timed_out && !interrupted && !backgrounded;
    if not_run {
        let reason = tool_content.trim().to_string();
        meta.insert("exitCode".into(), Value::String("not-run".into()));
        meta.insert("notRun".into(), Value::Bool(true));
        meta.insert("output".into(), Value::String(reason.clone()));
        meta.insert("reason".into(), Value::String(reason.clone()));
        meta.insert("snippet".into(), Value::String(cmd_preview));
        meta.insert(
            "badge".into(),
            Value::String(classify_not_run_badge(&reason).into()),
        );
        return;
    }
    meta.insert("output".into(), Value::String(output_text));
    if backgrounded {
        meta.insert("exitCode".into(), Value::String("background".into()));
        meta.insert("backgrounded".into(), Value::Bool(true));
        meta.insert("snippet".into(), Value::String(cmd_preview));
        meta.insert("badge".into(), Value::String("background".into()));
        return;
    }
    meta.insert(
        "exitCode".into(),
        Value::String(if timed_out {
            "timeout".into()
        } else {
            exit_code.clone()
        }),
    );
    meta.insert("snippet".into(), Value::String(cmd_preview));
    let badge = if interrupted {
        "interrupted".to_string()
    } else if timed_out {
        "timeout".to_string()
    } else if exit_code == "0" {
        "done".to_string()
    } else {
        format!("exit {exit_code}")
    };
    meta.insert("badge".into(), Value::String(badge));
}

fn build_insert_content(
    meta: &mut Map<String, Value>,
    fn_args: &Map<String, Value>,
    tool_content: &str,
    path: &str,
) {
    if let Some(Value::Array(edits)) = fn_args.get("edits") {
        if !edits.is_empty() {
            let mut paths: Vec<String> = Vec::new();
            let mut seen_paths: HashSet<String> = HashSet::new();
            for e in edits {
                if let Some(em) = e.as_object() {
                    let p = str_field_owned(em, "path", "?");
                    if seen_paths.insert(p.clone()) {
                        paths.push(p);
                    }
                }
            }
            let head = slice_chars(tool_content, 200);
            let m = inserted_header_re().captures(head);
            let ok_n = m
                .as_ref()
                .map(|c| c[1].to_string())
                .unwrap_or_else(|| "?".to_string());
            let total_n = m
                .as_ref()
                .map(|c| c[2].to_string())
                .unwrap_or_else(|| edits.len().to_string());
            let desc = str_field_owned(fn_args, "description", "");
            let label = if paths.len() == 1 {
                format!("{} ({ok_n}/{total_n} insertions)", paths[0])
            } else if paths.len() <= 3 {
                format!("{} ({ok_n}/{total_n} insertions)", paths.join(", "))
            } else {
                format!("{} files ({ok_n}/{total_n} insertions)", paths.len())
            };
            let snippet = if desc.is_empty() {
                label
            } else {
                format!("{label}  {desc}")
            };
            meta.insert("snippet".into(), Value::String(snippet));
            if m.is_none() {
                meta.insert("badge".into(), Value::String("failed".into()));
            }
            meta.insert("writeOk".into(), Value::Bool(ok_n == total_n));
            let edit_lines: Vec<&str> = tool_content
                .split('\n')
                .filter(|l| l.starts_with('['))
                .collect();
            let default_status = if m.is_some() { "ok" } else { "fail" };
            let mut summaries: Vec<Map<String, Value>> = Vec::new();
            let mut outside_flags: Vec<bool> = Vec::new();
            for (i, edit) in edits.iter().enumerate() {
                let Some(em) = edit.as_object() else {
                    continue;
                };
                let mut status = if i < edit_lines.len() {
                    default_status
                } else {
                    "fail"
                };
                let mut detail = String::new();
                let mut outside = false;
                if i < edit_lines.len() {
                    let line = edit_lines[i];
                    if let Some((_, rest)) = line.split_once("] FAIL") {
                        status = "fail";
                        detail = rest.trim().trim_start_matches([':', ' ']).to_string();
                        outside = line.contains(OUTSIDE_WORKSPACE_MARKER);
                    } else if let Some((_, rest)) = line.split_once("] OK") {
                        status = "ok";
                        detail = rest.trim().trim_start_matches([':', ' ']).to_string();
                    }
                }
                let mut summary = Map::new();
                summary.insert(
                    "path".into(),
                    Value::String(str_field_owned(em, "path", "?")),
                );
                summary.insert(
                    "description".into(),
                    em.get("description")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                );
                summary.insert("status".into(), Value::String(status.into()));
                summary.insert(
                    "detail".into(),
                    Value::String(slice_chars(&detail, 400).to_string()),
                );
                if outside {
                    summary.insert("outsideWorkspace".into(), Value::Bool(true));
                }
                summaries.push(summary);
                outside_flags.push(outside);
            }
            stamp_outside_workspace(meta, &summaries, &outside_flags);
            meta.insert(
                "editSummaries".into(),
                Value::Array(summaries.into_iter().map(Value::Object).collect()),
            );
            return;
        }
    }
    let desc = str_field_owned(fn_args, "description", "");
    let ok = tool_content.to_lowercase().starts_with("inserted ");
    let position = str_field_owned(fn_args, "position", "after");
    let snippet = if desc.is_empty() {
        format!("{path} ({position})")
    } else {
        format!("{path} ({position})  {desc}")
    };
    meta.insert("snippet".into(), Value::String(snippet));
    meta.insert(
        "badge".into(),
        Value::String((if ok { "inserted" } else { "failed" }).into()),
    );
    meta.insert("writeOk".into(), Value::Bool(ok));
}

fn build_inspect_video(meta: &mut Map<String, Value>, tool_content: &str) {
    if let Some(err) = tool_result_error_from_value(&Value::String(tool_content.to_string())) {
        meta.insert("type".into(), Value::String("error".into()));
        meta.insert("badge".into(), Value::String(err.code.clone()));
        let msg = if err.message.is_empty() {
            &err.code
        } else {
            &err.message
        };
        meta.insert(
            "snippet".into(),
            Value::String(slice_chars(msg, 120).replace('\n', " ")),
        );
        return;
    }
    let lines: Vec<&str> = tool_content.splitn(3, '\n').collect();
    let pick = if lines.len() > 1 { lines[1] } else { lines[0] };
    meta.insert(
        "snippet".into(),
        Value::String(slice_chars(pick, 120).into()),
    );
    meta.insert("badge".into(), Value::String("video".into()));
}

fn build_mcp_tool(meta: &mut Map<String, Value>, fn_name: &str, tool_content: &str) {
    let is_error = tool_content.starts_with('❌')
        || tool_content.starts_with("MCP Error")
        || tool_content.starts_with("MCP tool error")
        || tool_content.starts_with("MCP server not connected");
    if let Some((server_name, tool_name)) = parse_namespaced_mcp_name(fn_name) {
        meta.insert(
            "title".into(),
            Value::String(format!("🔌 {server_name}/{tool_name}")),
        );
        meta.insert("source".into(), Value::String(format!("MCP:{server_name}")));
        let badge = if is_error {
            format!("❌ {server_name}")
        } else {
            format!("🔌 {server_name}")
        };
        meta.insert("badge".into(), Value::String(badge));
    } else {
        meta.insert("title".into(), Value::String(format!("🔌 {fn_name}")));
        meta.insert(
            "badge".into(),
            Value::String((if is_error { "❌ MCP" } else { "🔌 MCP" }).into()),
        );
    }
    meta.insert(
        "snippet".into(),
        Value::String(slice_chars(tool_content, 120).replace('\n', " ")),
    );
}

fn build_default(meta: &mut Map<String, Value>, tool_content: &str) {
    meta.insert(
        "snippet".into(),
        Value::String(slice_chars(tool_content, 120).replace('\n', " ")),
    );
    meta.insert("badge".into(), Value::String(String::new()));
}

pub fn build_project_tool_meta(
    fn_name: &str,
    fn_args: &Map<String, Value>,
    tool_content: &str,
) -> Value {
    let chars = tool_content.chars().count();
    let mut meta = Map::new();
    meta.insert("title".into(), Value::String(fn_name.into()));
    meta.insert("source".into(), Value::String("Project".into()));
    meta.insert("fetched".into(), Value::Bool(true));
    meta.insert("fetchedChars".into(), Value::Number(chars.into()));
    meta.insert("url".into(), Value::String(String::new()));
    let path = str_field_owned(fn_args, "path", "");

    if fn_name.starts_with(MCP_TOOL_PREFIX) {
        build_mcp_tool(&mut meta, fn_name, tool_content);
    } else {
        match fn_name {
            "read_file" | "read_files" => build_read_files(&mut meta, fn_args, tool_content, &path),
            "search_files" | "grep_search" => build_search_files(&mut meta, fn_args, tool_content),
            "list_dir" => build_list_dir(&mut meta, tool_content, &path),
            "find_files" => build_find_files(&mut meta, fn_args, tool_content),
            "write_file" => build_write_file(&mut meta, fn_args, tool_content, &path),
            "edit_file" => build_edit_file(&mut meta, fn_name, fn_args, tool_content, &path),
            "apply_diff" | "apply_diffs" => {
                build_apply_diff(&mut meta, fn_name, fn_args, tool_content, &path)
            }
            "run_command" => build_run_command(&mut meta, fn_args, tool_content),
            "insert_content" | "insert_contents" => {
                build_insert_content(&mut meta, fn_args, tool_content, &path)
            }
            "inspect_video" => build_inspect_video(&mut meta, tool_content),
            _ => build_default(&mut meta, tool_content),
        }
    }
    stamp_execution_error(&mut meta, tool_content);
    Value::Object(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_run_command_and_read_files_meta() {
        let mut args = Map::new();
        args.insert("command".into(), json!("echo hi"));
        let m = build_project_tool_meta("run_command", &args, "$ echo hi\nhi\n[exit code: 0]\n");
        assert_eq!(m["badge"], "done");
        assert_eq!(m["exitCode"], "0");
        assert_eq!(m["output"], "hi");

        let mut rargs = Map::new();
        rargs.insert("path".into(), json!("src/lib.rs"));
        let rm = build_project_tool_meta("read_files", &rargs, "Error: file not found");
        assert_eq!(rm["type"], "error");
    }
}
