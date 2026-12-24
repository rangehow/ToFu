//! Tool-start display formatter (`format_tool_start`) across every ToFu tool family.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::util::{is_truthy, truncate_chars, value_to_py_str};

use super::browser::format_browser_start;
use super::mcp::{format_mcp_start, parse_namespaced_mcp_name};
use super::{
    first_nonempty, get_trimmed, humanize_tool_name, normalize_args_object, one_line,
    path_basename, short_url, tool_attention_kind, truncate_ellipsis, ToolStartDisplay,
};

/// Format the human-readable start-of-execution display for any ToFu tool call.
pub fn format_tool_start(tool_name: &str, args: &Value) -> ToolStartDisplay {
    let map = normalize_args_object(args);
    let attention_kind = tool_attention_kind(tool_name);
    let mut extra_fields = Map::new();

    // 1. Execution gateways
    if matches!(tool_name, "execute" | "execute_tools" | "execute_program") {
        extra_fields.insert("_hiddenToolAdapter".to_string(), Value::Bool(true));
        let query = format_execute_query(tool_name, &map);
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 2. Tool catalog search
    if tool_name == "search_tools" {
        let q = get_trimmed(&map, "query");
        let ns = get_trimmed(&map, "namespace");
        let describe = get_trimmed(&map, "describe");
        let names = map
            .get("names")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let query = if !describe.is_empty() {
            format!("Search tools: {}", truncate_ellipsis(&describe, 80))
        } else if !names.is_empty() {
            format!("Search tools: {}", truncate_ellipsis(&names, 80))
        } else {
            match (!q.is_empty(), !ns.is_empty()) {
                (true, true) => format!("Search tools: \"{}\" ({ns})", truncate_ellipsis(&q, 80)),
                (true, false) => format!("Search tools: \"{}\"", truncate_ellipsis(&q, 80)),
                (false, true) => format!("Search tools: {ns}"),
                (false, false) => "Search tools".to_string(),
            }
        };
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 3. Web search & fetch
    if tool_name == "web_search" {
        let query = format_web_search(&map, &mut extra_fields);
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }
    if matches!(tool_name, "web_fetch" | "fetch_url") {
        let query = format_web_fetch(&map, &mut extra_fields);
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }
    if matches!(
        tool_name,
        "download_file" | "resource_download" | "browser_download_url_to_server"
    ) {
        let target_url = get_trimmed(&map, "url");
        let short = short_url(&target_url, 60);
        let dq = if short.is_empty() {
            "Download URL to server".to_string()
        } else {
            format!("Download to server: {short}")
        };
        extra_fields.insert("_display_query".to_string(), Value::String(dq.clone()));
        extra_fields.insert("_serverDownload".to_string(), Value::Bool(true));
        let query = if target_url.is_empty() {
            dq
        } else {
            target_url
        };
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 4. Browser tools
    if tool_name.starts_with("browser_") {
        if let Some(query) = format_browser_start(tool_name, &map) {
            return ToolStartDisplay {
                query,
                attention_kind,
                extra_fields,
            };
        }
    }

    // 5. MCP tools (`mcp__<server>__<tool>` or `mcp_call`)
    if parse_namespaced_mcp_name(tool_name).is_some() || tool_name == "mcp_call" {
        let query = format_mcp_start(tool_name, &map);
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 6. Project, filesystem, patch, search, git, and code intelligence tools
    if let Some(query) = format_project_fs_start(tool_name, &map) {
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 7. Command execution & background handle tools
    if let Some(query) = format_command_start(tool_name, &map) {
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 8. Interactive, swarm, checklist, coordination, project-brain, scheduler, timer, desktop
    if let Some(query) = format_interactive_coord_start(tool_name, &map, &mut extra_fields) {
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 9. Memory, knowledge, artifacts, skills, conversations, paper, research, cinema, motion,
    //    produce, media, deliverables, resources, local serve
    if let Some(query) = format_domain_start(tool_name, &map, &mut extra_fields) {
        return ToolStartDisplay {
            query,
            attention_kind,
            extra_fields,
        };
    }

    // 10. Generic fallback: human-readable tool label + concise first semantic arg (never raw JSON)
    let query = format_generic_fallback(tool_name, &map);
    ToolStartDisplay {
        query,
        attention_kind,
        extra_fields,
    }
}

// ── Execution Gateways ───────────────────────────────────────────────────────

pub(crate) fn format_execute_query(tool_name: &str, args: &Map<String, Value>) -> String {
    if tool_name == "execute_program" {
        return "Programmatic tool call".to_string();
    }
    // Explicit program/code keys
    for key in ["program", "code"] {
        if args
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return "Programmatic tool call".to_string();
        }
    }
    // Direct `calls` field (execute_tools or normalized execute)
    if let Some(calls_val) = args.get("calls") {
        return format_calls_batch_label(calls_val);
    }
    // Unified `execute({ input: "..." })` payload classification matching execution-gateway.ts
    if let Some(input) = args.get("input").and_then(Value::as_str) {
        let trimmed = input.trim();
        if !trimmed.is_empty() {
            if let Some(after_brace) = trimmed.strip_prefix('{') {
                if let Ok(Value::Object(decoded)) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(calls_val) = decoded.get("calls") {
                        return format_calls_batch_label(calls_val);
                    }
                    if decoded.contains_key("execution") {
                        return "Tool execution batch".to_string();
                    }
                    return "Programmatic tool call".to_string();
                }
                // Malformed JSON object starting with reserved batch keys stays batch
                let rest = after_brace.trim_start();
                if rest.starts_with("\"calls\"") || rest.starts_with("\"execution\"") {
                    return "Tool execution batch".to_string();
                }
            }
            return "Programmatic tool call".to_string();
        }
    }
    "Tool execution batch".to_string()
}

fn format_calls_batch_label(calls_val: &Value) -> String {
    let calls: Vec<&Value> = match calls_val {
        Value::Object(_) => vec![calls_val],
        Value::Array(arr) => arr.iter().collect(),
        _ => Vec::new(),
    };
    let mut names = Vec::new();
    for call in &calls {
        if let Some(co) = call.as_object() {
            let func = co.get("function").and_then(Value::as_object);
            let name = co
                .get("name")
                .filter(|v| is_truthy(Some(*v)))
                .or_else(|| co.get("tool").filter(|v| is_truthy(Some(*v))))
                .or_else(|| {
                    func.and_then(|f| f.get("name"))
                        .filter(|v| is_truthy(Some(*v)))
                });
            if let Some(nv) = name {
                let s = value_to_py_str(nv);
                let t = s.trim();
                if !t.is_empty() {
                    names.push(t.to_string());
                }
            }
        }
    }
    if !names.is_empty() {
        let mut preview = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if names.len() > 3 {
            preview.push_str(&format!(" +{} more", names.len() - 3));
        }
        format!("Tool batch: {preview}")
    } else if !calls.is_empty() {
        format!("Tool batch ({} calls)", calls.len())
    } else {
        "Tool execution batch".to_string()
    }
}

// ── Web Search & Fetch ───────────────────────────────────────────────────────

fn format_web_search(args: &Map<String, Value>, extra: &mut Map<String, Value>) -> String {
    if let Some(queries) = args
        .get("queries")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let full_list: Vec<String> = queries
            .iter()
            .map(|s| {
                if let Some(so) = s.as_object() {
                    so.get("query")
                        .filter(|v| is_truthy(Some(*v)))
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string())
                } else if let Some(st) = s.as_str() {
                    let t = st.trim();
                    if t.is_empty() {
                        "?".to_string()
                    } else {
                        t.to_string()
                    }
                } else {
                    "?".to_string()
                }
            })
            .collect();
        extra.insert("_batchQueries".to_string(), json!(full_list));
        if full_list.len() == 1 {
            return full_list[0].clone();
        }
        let lines = full_list
            .iter()
            .map(|q| format!("• {q}"))
            .collect::<Vec<_>>()
            .join("\n");
        let display = format!("{} searches:\n{lines}", full_list.len());
        extra.insert("_display_query".to_string(), Value::String(display.clone()));
        return display;
    }
    let q = get_trimmed(args, "query");
    if q.is_empty() {
        "Web search".to_string()
    } else {
        q
    }
}

fn format_web_fetch(args: &Map<String, Value>, extra: &mut Map<String, Value>) -> String {
    if let Some(urls) = args
        .get("urls")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let full_list: Vec<String> = urls
            .iter()
            .map(|s| {
                if let Some(so) = s.as_object() {
                    so.get("url")
                        .filter(|v| is_truthy(Some(*v)))
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string())
                } else if let Some(st) = s.as_str() {
                    let t = st.trim();
                    if t.is_empty() {
                        "?".to_string()
                    } else {
                        t.to_string()
                    }
                } else {
                    "?".to_string()
                }
            })
            .collect();
        extra.insert("_batchUrls".to_string(), json!(full_list));
        if full_list.len() == 1 {
            let target_url = full_list[0].clone();
            let is_pdf = target_url
                .to_lowercase()
                .trim_end_matches('/')
                .ends_with(".pdf");
            let short = short_url(&target_url, 60);
            let dq = format!("{}{short}", if is_pdf { "PDF " } else { "" });
            extra.insert("_display_query".to_string(), Value::String(dq));
            return target_url;
        }
        let lines = full_list
            .iter()
            .map(|u| format!("• {u}"))
            .collect::<Vec<_>>()
            .join("\n");
        let display = format!("{} URLs:\n{lines}", full_list.len());
        extra.insert("_display_query".to_string(), Value::String(display.clone()));
        return display;
    }
    let target_url = get_trimmed(args, "url");
    if target_url.is_empty() {
        return "Fetch URL".to_string();
    }
    let is_pdf = target_url
        .to_lowercase()
        .trim_end_matches('/')
        .ends_with(".pdf");
    let short = short_url(&target_url, 60);
    let dq = format!("{}{short}", if is_pdf { "PDF " } else { "" });
    extra.insert("_display_query".to_string(), Value::String(dq));
    target_url
}

// ── Project / Filesystem / Git / Code Tools ──────────────────────────────────

fn split_rootname(path_str: &str) -> (&str, &str) {
    let Some((head, rest)) = path_str.split_once(':') else {
        return ("", path_str);
    };
    if head.is_empty() || head.contains('/') || head.contains('\\') {
        return ("", path_str);
    }
    if head.chars().count() == 1 && head.chars().next().is_some_and(|c| c.is_alphabetic()) {
        return ("", path_str);
    }
    (&path_str[..head.len() + 1], rest)
}

fn normalize_line_range(start: Option<i64>, end: Option<i64>) -> (Option<i64>, Option<i64>) {
    let s = start.map(|v| v.max(1));
    let e = end.map(|v| v.max(1));
    match (s, e) {
        (Some(a), Some(b)) if a > b => (Some(b), Some(a)),
        (None, Some(b)) => (Some(1), Some(b)),
        other => other,
    }
}

fn search_scope_label(spec: &Map<String, Value>) -> String {
    let inc = spec
        .get("include")
        .or_else(|| spec.get("glob"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let search_path = spec.get("path").and_then(Value::as_str).unwrap_or("");
    if !inc.is_empty() && !search_path.is_empty() {
        format!(" in {inc} ({search_path})")
    } else if !inc.is_empty() {
        format!(" in {inc}")
    } else if !search_path.is_empty() {
        format!(" in {search_path}")
    } else {
        String::new()
    }
}

fn find_label(spec: &Map<String, Value>) -> String {
    let search_path = spec.get("path").and_then(Value::as_str).unwrap_or("");
    let pat = spec
        .get("pattern")
        .or_else(|| spec.get("glob"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    if search_path.is_empty() {
        pat.to_owned()
    } else {
        format!("{pat} in {search_path}")
    }
}

/// Canonical `grep_search` batch entries carry `query` (the executor accepts
/// `query` or the `pattern` alias); the display label must read both.
fn grep_pattern_label(spec: &Map<String, Value>) -> &str {
    spec.get("query")
        .or_else(|| spec.get("pattern"))
        .and_then(Value::as_str)
        .unwrap_or("?")
}

fn resolve_read_line_range(obj: &Map<String, Value>) -> (Option<i64>, Option<i64>) {
    let sl = obj
        .get("start_line")
        .or_else(|| obj.get("offset"))
        .and_then(Value::as_i64);
    let el = obj.get("end_line").and_then(Value::as_i64);
    if el.is_some() {
        return normalize_line_range(sl, el);
    }
    if let Some(limit) = obj.get("limit").and_then(Value::as_i64).filter(|&n| n > 0) {
        let start = sl.unwrap_or(1).max(1);
        return (Some(start), Some(start.saturating_add(limit - 1)));
    }
    normalize_line_range(sl, None)
}

fn format_read_range_label(sl: Option<i64>, el: Option<i64>) -> Option<String> {
    match (sl, el) {
        (Some(s), Some(e)) => Some(format!("L{s}-{e}")),
        (Some(s), None) => Some(format!("L{s}+")),
        _ => None,
    }
}

fn collect_read_targets(
    obj: &Map<String, Value>,
) -> Option<(Vec<String>, HashMap<String, Vec<String>>)> {
    let parsed_reads: Option<Value> = match obj.get("reads") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(other) => Some(other.clone()),
        None => None,
    };
    let parsed_paths: Option<Value> = match obj.get("paths") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(other) => Some(other.clone()),
        None => None,
    };
    let reads_arr: Option<Vec<Value>> = match parsed_reads {
        Some(Value::Array(a)) if !a.is_empty() => Some(a),
        _ => match parsed_paths {
            Some(Value::Array(a)) if !a.is_empty() => Some(a),
            _ if !first_nonempty(obj, &["path", "file_path"]).is_empty() => {
                Some(vec![Value::Object(obj.clone())])
            }
            _ => None,
        },
    };
    let reads = reads_arr?;
    let top_range = {
        let (sl, el) = resolve_read_line_range(obj);
        format_read_range_label(sl, el)
    };
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    for r in reads {
        if let Some(s) = r.as_str() {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !grouped.contains_key(trimmed) {
                order.push(trimmed.to_owned());
                grouped.insert(trimmed.to_owned(), Vec::new());
            }
            if let Some(ref rng) = top_range {
                let entry = grouped.get_mut(trimmed).expect("inserted");
                if !entry.contains(rng) {
                    entry.push(rng.clone());
                }
            }
            continue;
        }
        let Some(robj) = r.as_object() else {
            continue;
        };
        let p = first_nonempty(robj, &["path", "file_path"]);
        let p = if p.is_empty() { "?".to_owned() } else { p };
        let (sl, el) = resolve_read_line_range(robj);
        let range = format_read_range_label(sl, el);
        if !grouped.contains_key(&p) {
            order.push(p.clone());
            grouped.insert(p.clone(), Vec::new());
        }
        if let Some(rng) = range {
            grouped.get_mut(&p).expect("inserted").push(rng);
        }
    }
    if order.is_empty() {
        return None;
    }
    Some((order, grouped))
}

fn format_read_targets(
    order: &[String],
    grouped: &HashMap<String, Vec<String>>,
    single_full_path: bool,
) -> String {
    let n_files = order.len();
    if single_full_path && n_files == 1 {
        let p = &order[0];
        let ranges = &grouped[p];
        if !ranges.is_empty() {
            return format!("Read {p} {}", ranges.join(", "));
        }
        return format!("Read {p}");
    }
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for p in order {
        let (_, bare) = split_rootname(p);
        let base = bare.rsplit('/').next().unwrap_or(bare);
        *base_counts.entry(base.to_owned()).or_insert(0) += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for p in order.iter().take(4) {
        let display_name = if p.starts_with("att_media_") || p.starts_with("att_txt_") {
            format!("uploaded attachment {p}")
        } else {
            let (prefix, bare) = split_rootname(p);
            let base = bare.rsplit('/').next().unwrap_or(bare);
            let is_dup = base_counts.get(base).copied().unwrap_or(0) > 1;
            let name = if is_dup {
                let segs: Vec<&str> = bare.rsplitn(3, '/').collect();
                if segs.len() >= 2 {
                    format!("{}/{}", segs[1], segs[0])
                } else {
                    base.to_owned()
                }
            } else {
                base.to_owned()
            };
            format!("{prefix}{name}")
        };
        let ranges = &grouped[p];
        if !ranges.is_empty() {
            parts.push(format!("{display_name} {}", ranges.join(", ")));
        } else {
            parts.push(display_name);
        }
    }
    let suffix = if n_files > 4 {
        format!(" +{} more", n_files - 4)
    } else {
        String::new()
    };
    let plural = if n_files != 1 { "s" } else { "" };
    format!("Read {n_files} file{plural}: {}{suffix}", parts.join("; "))
}

fn format_read_file(obj: &Map<String, Value>) -> String {
    match collect_read_targets(obj) {
        Some((order, grouped)) => format_read_targets(&order, &grouped, true),
        None => "Read file".to_owned(),
    }
}

fn format_read_files(obj: &Map<String, Value>) -> String {
    match collect_read_targets(obj) {
        Some((order, grouped)) => format_read_targets(&order, &grouped, false),
        None => "Read files (empty)".to_owned(),
    }
}

fn extract_patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        let candidate = line
            .strip_prefix("*** Update File:")
            .or_else(|| line.strip_prefix("*** Add File:"))
            .or_else(|| line.strip_prefix("*** Delete File:"))
            .or_else(|| line.strip_prefix("+++ b/"))
            .or_else(|| line.strip_prefix("+++ "))
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != "/dev/null");
        if let Some(p) = candidate {
            if !paths.iter().any(|x| x == p) {
                paths.push(p.to_string());
            }
        }
    }
    paths
}

fn format_project_fs_start(tool_name: &str, obj: &Map<String, Value>) -> Option<String> {
    let out = match tool_name {
        "read_file" => format_read_file(obj),
        "read_files" => format_read_files(obj),
        "write_file" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let desc = get_trimmed(obj, "description");
            if desc.is_empty() {
                format!("Write {p}")
            } else {
                format!("Write {p} — {desc}")
            }
        }
        "edit_file" | "multi_edit" => {
            if let Some(edits) = obj
                .get("edits")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let batch_path = obj.get("path").and_then(Value::as_str);
                let mut paths: Vec<String> = Vec::new();
                for e in edits {
                    let Some(eo) = e.as_object() else { continue };
                    let p = eo
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or(batch_path.filter(|s| !s.is_empty()))
                        .unwrap_or("?");
                    if !paths.iter().any(|x| x == p) {
                        paths.push(p.to_owned());
                    }
                }
                let desc = get_trimmed(obj, "description");
                let label = if paths.len() == 1 {
                    format!("Edit {}", paths[0])
                } else {
                    format!("Edit {} files", paths.len())
                };
                if desc.is_empty() {
                    label
                } else {
                    format!("{label} — {desc}")
                }
            } else {
                let p = first_nonempty(obj, &["path", "file_path"]);
                let desc = get_trimmed(obj, "description");
                if p.is_empty() {
                    "Edit (empty)".to_owned()
                } else if desc.is_empty() {
                    format!("Edit {p}")
                } else {
                    format!("Edit {p} — {desc}")
                }
            }
        }
        "apply_diff" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let desc = get_trimmed(obj, "description");
            if desc.is_empty() {
                format!("Patch {p}")
            } else {
                format!("Patch {p} — {desc}")
            }
        }
        "apply_diffs" => {
            if let Some(edits) = obj
                .get("edits")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let mut paths: Vec<String> = Vec::new();
                for e in edits {
                    let Some(eo) = e.as_object() else { continue };
                    let p = eo.get("path").and_then(Value::as_str).unwrap_or("?");
                    if !paths.iter().any(|x| x == p) {
                        paths.push(p.to_owned());
                    }
                }
                let desc = get_trimmed(obj, "description");
                let label = if paths.len() == 1 {
                    format!("Patch {}", paths[0])
                } else if paths.len() <= 3 {
                    format!("Patch {}", paths.join(", "))
                } else {
                    format!("Patch {} files", paths.len())
                };
                if desc.is_empty() {
                    label
                } else {
                    format!("{label} — {desc}")
                }
            } else {
                "Patch (empty)".to_owned()
            }
        }
        "insert_content" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let desc = get_trimmed(obj, "description");
            let pos = obj
                .get("position")
                .and_then(Value::as_str)
                .unwrap_or("after");
            if desc.is_empty() {
                format!("Insert into {p} ({pos})")
            } else {
                format!("Insert into {p} ({pos}) — {desc}")
            }
        }
        "insert_contents" => {
            if let Some(edits) = obj
                .get("edits")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let mut paths: Vec<String> = Vec::new();
                for e in edits {
                    let Some(eo) = e.as_object() else { continue };
                    let p = eo.get("path").and_then(Value::as_str).unwrap_or("?");
                    if !paths.iter().any(|x| x == p) {
                        paths.push(p.to_owned());
                    }
                }
                let desc = get_trimmed(obj, "description");
                let label = if paths.len() == 1 {
                    format!("Insert into {}", paths[0])
                } else if paths.len() <= 3 {
                    format!("Insert into {}", paths.join(", "))
                } else {
                    format!("Insert into {} files", paths.len())
                };
                if desc.is_empty() {
                    label
                } else {
                    format!("{label} — {desc}")
                }
            } else {
                "Insert (empty)".to_owned()
            }
        }
        "delete_file" => {
            let p = first_nonempty(obj, &["path", "file_path"]);
            if p.is_empty() {
                "Delete file".to_owned()
            } else {
                format!("Delete {p}")
            }
        }
        "move_file" => {
            let src = first_nonempty(obj, &["from", "source", "old_path", "path"]);
            let dst = first_nonempty(obj, &["to", "destination", "new_path"]);
            match (src.is_empty(), dst.is_empty()) {
                (false, false) => format!("Move {src} → {dst}"),
                (false, true) => format!("Move {src}"),
                _ => "Move file".to_owned(),
            }
        }
        "apply_patch" => {
            let p = get_trimmed(obj, "path");
            if !p.is_empty() {
                format!("Apply patch: {p}")
            } else {
                let patch = first_nonempty(obj, &["patch", "diff"]);
                let paths = extract_patch_paths(&patch);
                if paths.len() == 1 {
                    format!("Apply patch: {}", paths[0])
                } else if !paths.is_empty() && paths.len() <= 3 {
                    format!("Apply patch: {}", paths.join(", "))
                } else if !paths.is_empty() {
                    format!("Apply patch: {} files", paths.len())
                } else {
                    "Apply patch".to_owned()
                }
            }
        }
        "list_dir" | "list_files" => {
            let p = obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(".");
            format!("List {p}")
        }
        "glob" | "find_files" => {
            if let Some(searches) = obj
                .get("searches")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let n = searches.len();
                let entries: Vec<String> = searches
                    .iter()
                    .take(4)
                    .filter_map(Value::as_object)
                    .map(find_label)
                    .collect();
                let suffix = if n > 4 {
                    format!(" +{} more", n - 4)
                } else {
                    String::new()
                };
                format!("Find {n} patterns: {}{suffix}", entries.join("; "))
            } else {
                format!("Find {}", find_label(obj))
            }
        }
        "grep_search" | "search_files" => {
            if let Some(searches) = obj
                .get("searches")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let n = searches.len();
                let entries: Vec<String> = searches
                    .iter()
                    .take(4)
                    .filter_map(Value::as_object)
                    .map(|s| {
                        let pat = grep_pattern_label(s);
                        format!("/{}/{}", truncate_chars(pat, 30), search_scope_label(s))
                    })
                    .collect();
                let suffix = if n > 4 {
                    format!(" +{} more", n - 4)
                } else {
                    String::new()
                };
                format!("Search {n} patterns: {}{suffix}", entries.join("; "))
            } else {
                let pat = grep_pattern_label(obj);
                format!(
                    "Search /{}/{}",
                    truncate_chars(pat, 40),
                    search_scope_label(obj)
                )
            }
        }
        "repo_map" => {
            let p = get_trimmed(obj, "path");
            let q = first_nonempty(obj, &["query", "focus"]);
            match (!p.is_empty(), !q.is_empty()) {
                (true, true) => format!("Repo map: {p} ({})", truncate_ellipsis(&q, 50)),
                (true, false) => format!("Repo map: {p}"),
                (false, true) => format!("Repo map: {}", truncate_ellipsis(&q, 60)),
                (false, false) => "Repo map".to_owned(),
            }
        }
        "code_symbols" => {
            let sym = first_nonempty(obj, &["query", "symbol", "name"]);
            let p = get_trimmed(obj, "path");
            match (!sym.is_empty(), !p.is_empty()) {
                (true, true) => format!("Code symbols: {} in {p}", truncate_ellipsis(&sym, 50)),
                (true, false) => format!("Code symbols: {}", truncate_ellipsis(&sym, 60)),
                (false, true) => format!("Code symbols: {p}"),
                (false, false) => "Code symbols".to_owned(),
            }
        }
        "git_status" => {
            let p = get_trimmed(obj, "path");
            if p.is_empty() {
                "Git status".to_owned()
            } else {
                format!("Git status ({p})")
            }
        }
        "git_diff" => {
            let target = first_nonempty(obj, &["path", "ref", "base", "target"]);
            let staged = is_truthy(obj.get("staged"));
            match (!target.is_empty(), staged) {
                (true, true) => format!("Git diff --staged: {target}"),
                (true, false) => format!("Git diff: {target}"),
                (false, true) => "Git diff --staged".to_owned(),
                (false, false) => "Git diff".to_owned(),
            }
        }
        "git_log" => {
            let target = first_nonempty(obj, &["path", "ref", "branch"]);
            if target.is_empty() {
                "Git log".to_owned()
            } else {
                format!("Git log: {target}")
            }
        }
        "create_project" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let nm = get_trimmed(obj, "name");
            if nm.is_empty() {
                format!("Create project {p}")
            } else {
                format!("Create project {p} (name={nm})")
            }
        }
        _ => return None,
    };
    Some(out)
}

// ── Command Execution & Background Handles ───────────────────────────────────

const HANDLE_ARG_KEYS: &[&str] = &[
    "id",
    "command_id",
    "agent_id",
    "task_id",
    "ids",
    "command_ids",
    "agent_ids",
    "task_ids",
];

fn handle_ids(ao: &Map<String, Value>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for key in HANDLE_ARG_KEYS {
        let Some(value) = ao.get(*key) else {
            continue;
        };
        let items: Vec<&Value> = match value {
            Value::Array(arr) => arr.iter().collect(),
            other => vec![other],
        };
        for item in items {
            if item.is_null() {
                continue;
            }
            let s = value_to_py_str(item);
            let trimmed = s.trim();
            if !trimmed.is_empty() && !seen.iter().any(|x| x == trimmed) {
                seen.push(trimmed.to_string());
            }
        }
    }
    seen
}

fn handle_label(args: &Map<String, Value>, handle: &str) -> String {
    if let Some(labels) = args.get("_handle_labels").and_then(Value::as_object) {
        if let Some(lbl) = labels.get(handle).and_then(Value::as_str) {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    handle.to_string()
}

fn format_command_start(tool_name: &str, args: &Map<String, Value>) -> Option<String> {
    let out = match tool_name {
        "run_command" => {
            let desc = get_trimmed(args, "description");
            if !desc.is_empty() {
                one_line(&desc, 120)
            } else {
                let cmd = get_trimmed(args, "command");
                if cmd.is_empty() {
                    "Run command".to_string()
                } else {
                    format!("$ {}", one_line(&cmd, 120))
                }
            }
        }
        "code_exec" => {
            let desc = get_trimmed(args, "description");
            if !desc.is_empty() {
                one_line(&desc, 120)
            } else {
                let cmd = first_nonempty(args, &["command", "code"]);
                if cmd.is_empty() {
                    "Run code".to_string()
                } else {
                    format!("$ {}", one_line(&cmd, 120))
                }
            }
        }
        "poll" | "check_background_command" => {
            let handles = handle_ids(args);
            let waiting = if is_truthy(args.get("wait_s")) {
                " (wait)"
            } else {
                ""
            };
            if handles.len() == 1 {
                format!("Poll: {}{waiting}", handle_label(args, &handles[0]))
            } else if !handles.is_empty() {
                let first = handle_label(args, &handles[0]);
                format!(
                    "Poll {} handles: {first} +{}{waiting}",
                    handles.len(),
                    handles.len() - 1
                )
            } else {
                "Poll background handles".to_string()
            }
        }
        "kill" | "kill_background_command" => {
            let handle = first_nonempty(args, &["id", "command_id"]);
            if handle.is_empty() {
                "Kill background handle".to_string()
            } else {
                format!("Kill: {}", handle_label(args, &handle))
            }
        }
        _ => return None,
    };
    Some(out)
}

// ── Interactive / Coordination / Swarm / Scheduler / Project / Desktop ───────

fn workflow_tool_label(fn_name: &str) -> Option<&'static str> {
    match fn_name {
        "get_conversation_status" => Some("Read conversation execution status"),
        "control_conversation" => Some("Continue, retry or stop a conversation"),
        "create_conversation" => Some("Create a project conversation"),
        "dispatch_project_assignment" => Some("Dispatch a project assignment"),
        "get_project_assignment" => Some("Read a project assignment"),
        "report_to_user" => Some("Send a Coordinator update"),
        "update_task_progress" => Some("Update the task board"),
        "get_project_workers" => Some("Read project Workers"),
        "cancel_project_work" => Some("Cancel project work"),
        "finish_project_request" => Some("Finish project request"),
        "request_user_decision" => Some("Request a project decision"),
        "delegate_project_work" => Some("Delegate project work"),
        "await_project_workers" => Some("Wait for Worker results"),
        "review_project_work" => Some("Review Worker evidence"),
        "route_to_project" => Some("Forward a request to a Project Router"),
        "get_router_projects" => Some("Read Project Routers"),
        "list_project_leads" => Some("List project leads and owner resources"),
        "router_portfolio" => Some("Read the project portfolio"),
        "router_project" => Some("Manage a project and its Project Router"),
        "owner_settings" => Some("Read or change a reversible owner setting"),
        "router_instruction_create" => Some("Record a standing instruction"),
        "router_instruction_list" => Some("List standing instructions"),
        "router_instruction_cancel" => Some("Cancel a standing instruction"),
        "restart_server" => Some("Restart Tofu for the owner"),
        "repair_project" => Some("Recover a Project Router or replace the current lead binding"),
        "broadcast_project_message" => Some("Broadcast a message to every lead and running Worker"),
        "watchdog_snapshot" => Some("Read router health"),
        "watchdog_resolve_signals" => Some("Close fault signals"),
        "watchdog_schedule_recheck" => Some("Schedule a Watchdog re-check"),
        "watchdog_message" => Some("Send a Watchdog message"),
        "watchdog_notify_router" => Some("Notify the Global Router"),
        "watchdog_configure_review" => Some("Configure the Watchdog review"),
        "resume_stalled_continuation" => Some("Resume a stalled lead"),
        "send_project_message" => Some("Send a project message"),
        "get_project_messages" => Some("Read project messages"),
        "consider_project_message" => Some("Consider a project message"),
        "list_agents" => Some("List retained agents"),
        "manage_agents" => Some("Manage retained agents"),
        "publish_response_asset" => Some("Publish a response asset"),
        "publish_response_file" => Some("Publish a response file"),
        "publish_rich_response" => Some("Publish a rich response"),
        "inspect_tool_effect" => Some("Inspect a tool effect"),
        "channel_threads" => Some("List channel threads"),
        "channel_read" => Some("Read channel events"),
        "channel_send" | "channels_send" => Some("Send a channel message"),
        "channels_list" => Some("List channels"),
        "channel_configure_thread" => Some("Configure a channel thread"),
        "channel_subscribe" => Some("Subscribe a conversation to a thread"),
        "channel_unsubscribe" => Some("Unsubscribe a conversation from a thread"),
        "channel_outbox" => Some("Read the channel outbox"),
        "channel_outbox_approve" => Some("Decide a channel draft"),
        _ => None,
    }
}

fn format_interactive_coord_start(
    tool_name: &str,
    args: &Map<String, Value>,
    extra: &mut Map<String, Value>,
) -> Option<String> {
    if let Some(label) = workflow_tool_label(tool_name) {
        return Some(label.to_string());
    }
    let out = match tool_name {
        "ask_human" | "ask_user_question" => {
            let raw = first_nonempty(args, &["question", "prompt"]);
            if raw.is_empty() {
                "Ask human".to_string()
            } else {
                truncate_ellipsis(&raw, 2000)
            }
        }
        "request_approval" => {
            let reason = first_nonempty(args, &["summary", "reason", "action", "question"]);
            if reason.is_empty() {
                "Request approval".to_string()
            } else {
                format!("Request approval: {}", truncate_ellipsis(&reason, 120))
            }
        }
        "todo_write" => {
            let todos = args
                .get("todos")
                .or_else(|| args.get("items"))
                .and_then(Value::as_array);
            match todos {
                Some(arr) if !arr.is_empty() => {
                    let total = arr.len();
                    let done = arr
                        .iter()
                        .filter(|t| {
                            t.as_object()
                                .and_then(|o| o.get("status"))
                                .and_then(Value::as_str)
                                == Some("completed")
                        })
                        .count();
                    let plural = if total != 1 { "s" } else { "" };
                    let mut display = format!("Checklist: {total} step{plural}");
                    if done > 0 {
                        display.push_str(&format!(" ({done} done)"));
                    }
                    display
                }
                _ => "Updating checklist".to_string(),
            }
        }
        "todo_list" => "Read checklist".to_string(),
        "spawn_agents" | "spawn_subagent" => {
            let n = args
                .get("agents")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if n > 0 {
                extra.insert("_swarm".to_string(), Value::Bool(true));
                let plural = if n != 1 { "s" } else { "" };
                format!("Spawning {n} agent{plural}…")
            } else if tool_name == "spawn_subagent" {
                extra.insert("_swarm".to_string(), Value::Bool(true));
                let role = first_nonempty(args, &["role", "name"]);
                if role.is_empty() {
                    "Spawning subagent…".to_string()
                } else {
                    format!("Spawning subagent: {}", truncate_ellipsis(&role, 60))
                }
            } else {
                "Spawning agents…".to_string()
            }
        }
        "await_agents" => {
            let ids = args.get("ids").and_then(Value::as_array);
            let mode = args
                .get("mode")
                .map(value_to_py_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "any".to_string());
            match ids {
                Some(arr) if !arr.is_empty() => {
                    let plural = if arr.len() != 1 { "s" } else { "" };
                    format!("Awaiting {} agent{plural} ({mode})", arr.len())
                }
                _ => format!("Awaiting all running agents ({mode})"),
            }
        }
        "get_agent_result" => {
            if let Some(arr) = args.get("agent_ids").and_then(Value::as_array) {
                if arr.len() > 1 {
                    return Some(format!("Fetching {} agent results", arr.len()));
                }
                if arr.len() == 1 {
                    let single = if arr[0].is_null() {
                        String::new()
                    } else {
                        value_to_py_str(&arr[0])
                    };
                    return Some(if single.is_empty() {
                        "Fetching agent result".to_string()
                    } else {
                        format!("Fetching result for {single}")
                    });
                }
            }
            let single = get_trimmed(args, "agent_id");
            if single.is_empty() {
                "Fetching agent result".to_string()
            } else {
                format!("Fetching result for {single}")
            }
        }
        "subagent_status" | "swarm_status" => {
            let id = first_nonempty(args, &["agent_id", "swarm_run_id", "id"]);
            if id.is_empty() {
                "Check agent status".to_string()
            } else {
                format!("Agent status: {id}")
            }
        }
        "terminate_subagent" => {
            let id = first_nonempty(args, &["agent_id", "id"]);
            if id.is_empty() {
                "Terminate subagent".to_string()
            } else {
                format!("Terminate subagent: {id}")
            }
        }
        "send_agent_message" => {
            let id = first_nonempty(args, &["agent_id", "to", "recipient"]);
            if id.is_empty() {
                "Send message to agent".to_string()
            } else {
                format!("Message agent: {id}")
            }
        }
        // Project brain & integration
        "project_info" => "Read project info".to_string(),
        "project_list" => "List projects".to_string(),
        "worktree_list" => "List Git worktrees".to_string(),
        "worktree_create" => {
            let b = first_nonempty(args, &["branch", "name", "path"]);
            if b.is_empty() {
                "Create Git worktree".to_string()
            } else {
                format!("Create worktree: {b}")
            }
        }
        "worktree_remove" => {
            let b = first_nonempty(args, &["branch", "path", "name"]);
            if b.is_empty() {
                "Remove Git worktree".to_string()
            } else {
                format!("Remove worktree: {b}")
            }
        }
        "project_board_read" => "Read the project board".to_string(),
        "project_charter_read" => "Read the project charter".to_string(),
        "project_charter_propose" => {
            let title = get_trimmed(args, "title");
            if title.is_empty() {
                "Propose a charter amendment".to_string()
            } else {
                format!("Propose to charter: {title}")
            }
        }
        "project_peer_status" => {
            let title = get_trimmed(args, "_conv_title");
            let cid = get_trimmed(args, "conv_id");
            if !title.is_empty() {
                format!("Peer status: \"{title}\"")
            } else if !cid.is_empty() {
                format!("Peer status: conv {}", truncate_chars(&cid, 8))
            } else {
                "Live peer status".to_string()
            }
        }
        "project_feed_read" => "Read the project activity feed".to_string(),
        "project_message" => {
            let title = get_trimmed(args, "_conv_title");
            let to = get_trimmed(args, "to_conv_id");
            if !title.is_empty() {
                format!("Message → \"{title}\"")
            } else if !to.is_empty() {
                format!("Message → conv {}", truncate_chars(&to, 8))
            } else {
                "Send a peer message".to_string()
            }
        }
        "project_intervene" => {
            let title = get_trimmed(args, "_conv_title");
            let to = get_trimmed(args, "to_conv_id");
            let kind = if is_truthy(args.get("hard_abort")) {
                "Hard intervene"
            } else {
                "Advisory intervene"
            };
            if !title.is_empty() {
                format!("{kind} → \"{title}\"")
            } else if !to.is_empty() {
                format!("{kind} → conv {}", truncate_chars(&to, 8))
            } else {
                kind.to_string()
            }
        }
        other if other.starts_with("project_board_") => {
            let verb = &other["project_board_".len()..];
            let tid = get_trimmed(args, "task_id");
            if tid.is_empty() {
                format!("Board {verb}")
            } else {
                format!("Board {verb}: {tid}")
            }
        }
        other if other.starts_with("coordinator_") => {
            let rest = &other["coordinator_".len()..].replace('_', " ");
            let detail = first_nonempty(args, &["summary", "title", "task_id", "status"]);
            if detail.is_empty() {
                format!("Coordinator {rest}")
            } else {
                format!("Coordinator {rest}: {}", truncate_ellipsis(&detail, 60))
            }
        }
        "integration_status" => "Check Git integration status".to_string(),
        "integration_checkpoint" => {
            let s = get_trimmed(args, "summary");
            if s.is_empty() {
                "Checkpoint Git integration".to_string()
            } else {
                format!("Checkpoint Git integration: {s}")
            }
        }
        "integration_submit" => {
            let s = get_trimmed(args, "summary");
            if s.is_empty() {
                "Submit Git integration".to_string()
            } else {
                format!("Submit Git integration: {s}")
            }
        }
        other if other.starts_with("integration_") => {
            let rest = &other["integration_".len()..].replace('_', " ");
            let s = first_nonempty(args, &["summary", "branch"]);
            if s.is_empty() {
                format!("Git integration {rest}")
            } else {
                format!("Git integration {rest}: {}", truncate_ellipsis(&s, 60))
            }
        }
        // Scheduler & timers
        "schedule_create" => {
            let name = get_trimmed(args, "name");
            let sched = get_trimmed(args, "schedule");
            let mut d = if name.is_empty() {
                "Create schedule".to_string()
            } else {
                format!("Create schedule \"{name}\"")
            };
            if !sched.is_empty() {
                d.push_str(&format!(" · {sched}"));
            }
            d
        }
        "schedule_list" => "List scheduled tasks".to_string(),
        "schedule_manage" => {
            let action = get_trimmed(args, "action");
            if action.is_empty() {
                "Manage schedule".to_string()
            } else {
                format!("Schedule: {action}")
            }
        }
        "await_task" => {
            let action = get_trimmed(args, "action");
            if action.is_empty() {
                "Await task".to_string()
            } else {
                format!("Await task: {action}")
            }
        }
        "timer_create" => {
            let instr = get_trimmed(args, "check_instruction");
            let clip = truncate_ellipsis(&instr, 60);
            if clip.is_empty() {
                "Create timer watcher".to_string()
            } else {
                format!("Create timer watcher: {clip}")
            }
        }
        "timer_manage" => {
            let action = get_trimmed(args, "action");
            if action.is_empty() {
                "Manage timer watcher".to_string()
            } else {
                format!("Timer watcher: {action}")
            }
        }
        other if other.starts_with("timer_") => {
            let rest = &other["timer_".len()..].replace('_', " ");
            let detail = first_nonempty(args, &["action", "check_instruction", "timer_id"]);
            if detail.is_empty() {
                format!("Timer {rest}")
            } else {
                format!("Timer {rest}: {}", truncate_ellipsis(&detail, 60))
            }
        }
        other if other.starts_with("schedule_") => {
            let rest = &other["schedule_".len()..].replace('_', " ");
            let detail = first_nonempty(args, &["name", "action", "schedule_id"]);
            if detail.is_empty() {
                format!("Schedule {rest}")
            } else {
                format!("Schedule {rest}: {}", truncate_ellipsis(&detail, 60))
            }
        }
        // Desktop & device
        "desktop_list_files" => {
            let path = get_trimmed(args, "path");
            if path.is_empty() {
                "List local files".to_string()
            } else {
                format!("List local files: {path}")
            }
        }
        "desktop_read_file" => {
            let path = get_trimmed(args, "path");
            if path.is_empty() {
                "Read local file".to_string()
            } else {
                format!("Read local file: {path}")
            }
        }
        "desktop_write_file" => {
            let path = get_trimmed(args, "path");
            if path.is_empty() {
                "Write local file".to_string()
            } else {
                format!("Write local file: {path}")
            }
        }
        "desktop_open_file" => {
            let path = get_trimmed(args, "path");
            if path.is_empty() {
                "Open file on desktop".to_string()
            } else {
                format!("Open on desktop: {path}")
            }
        }
        "desktop_open_app" => {
            let app = get_trimmed(args, "app");
            if app.is_empty() {
                "Open desktop app".to_string()
            } else {
                format!("Open app: {app}")
            }
        }
        "desktop_run_command" => {
            let cmd = get_trimmed(args, "command");
            if cmd.is_empty() {
                "Run desktop command".to_string()
            } else {
                format!("Run on desktop: {cmd}")
            }
        }
        "desktop_screenshot" => "Screenshot the desktop".to_string(),
        "desktop_gui_action" => {
            let action = get_trimmed(args, "action");
            let text = get_trimmed(args, "text");
            let mut d = if action.is_empty() {
                "Desktop GUI action".to_string()
            } else {
                format!("Desktop GUI: {action}")
            };
            if !text.is_empty() {
                d.push_str(&format!(" \"{}\"", truncate_ellipsis(&text, 40)));
            }
            d
        }
        "desktop_clipboard" => {
            let action = get_trimmed(args, "action");
            if action.is_empty() {
                "Desktop clipboard".to_string()
            } else {
                format!("Desktop clipboard: {action}")
            }
        }
        "desktop_system_info" => {
            let kind = args
                .get("type")
                .filter(|v| is_truthy(Some(*v)))
                .map(value_to_py_str)
                .unwrap_or_else(|| "overview".to_string());
            format!("Desktop system info [{}]", kind.trim())
        }
        "await_device" => {
            let device = get_trimmed(args, "device");
            let reason = get_trimmed(args, "reason");
            let mut d = if device.is_empty() {
                "Wait for a device".to_string()
            } else {
                format!("Wait for device: {device}")
            };
            if !reason.is_empty() {
                d.push_str(&format!(" · {}", truncate_ellipsis(&reason, 60)));
            }
            d
        }
        _ => return None,
    };
    Some(out)
}

// ── Memory, Knowledge, Artifacts, Skills, Paper, Research, Media, Resources ──

fn clock_hms(val: &Value) -> String {
    let f = match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(f) = f.filter(|x| x.is_finite()) else {
        return String::new();
    };
    let secs = (f as i64).max(0) as u64;
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

fn format_zoom(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e6 {
        format!("{}", x as i64)
    } else {
        let s = format!("{x:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn format_domain_start(
    tool_name: &str,
    args: &Map<String, Value>,
    extra: &mut Map<String, Value>,
) -> Option<String> {
    let out = match tool_name {
        // Memory & working facts
        "read_working_facts" => "Reading working facts and source versions".to_string(),
        "record_working_fact" => {
            let txt = get_trimmed(args, "text");
            if txt.is_empty() {
                "Recording working fact".to_string()
            } else {
                format!("Recording working fact: {}", truncate_chars(&txt, 120))
            }
        }
        "create_memory" | "save_memory" => {
            let name = first_nonempty(args, &["name", "title", "key"]);
            if name.is_empty() {
                "Saving memory".to_string()
            } else {
                format!("Saving memory: {name}")
            }
        }
        "update_memory" => {
            let mid = first_nonempty(args, &["memory_id", "id", "name"]);
            if mid.is_empty() {
                "Updating memory".to_string()
            } else {
                format!("Updating memory: {mid}")
            }
        }
        "delete_memory" => {
            let mid = first_nonempty(args, &["memory_id", "id"]);
            if mid.is_empty() {
                "Deleting memory".to_string()
            } else {
                format!("Deleting memory: {mid}")
            }
        }
        "merge_memories" => {
            let n = args
                .get("memory_ids")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let name = first_nonempty(args, &["name", "title"]);
            let name = if name.is_empty() { "?" } else { name.as_str() };
            format!("Merging {n} memories → {name}")
        }
        "search_memories" | "recall_memory" => {
            let query = get_trimmed(args, "query");
            if let Some(mid_val) = args.get("memory_id").filter(|v| is_truthy(Some(*v))) {
                let mid = value_to_py_str(mid_val);
                format!("Looking up memory: {}", truncate_chars(&mid, 80))
            } else if args.get("mode").and_then(Value::as_str) == Some("owner") {
                format!("Searching owner memory: {}", truncate_chars(&query, 80))
            } else if !query.is_empty() {
                format!("Searching memories: {}", truncate_chars(&query, 80))
            } else {
                "Searching memories".to_string()
            }
        }

        // Knowledge
        "search_knowledge" | "knowledge_search" => {
            let q = get_trimmed(args, "query");
            if q.is_empty() {
                "Searching local knowledge".to_string()
            } else {
                format!("Searching local knowledge: {q}")
            }
        }
        "knowledge_get" => {
            let id = first_nonempty(args, &["id", "doc_id", "path", "title"]);
            if id.is_empty() {
                "Read knowledge entry".to_string()
            } else {
                format!("Read knowledge: {}", truncate_ellipsis(&id, 80))
            }
        }
        "knowledge_list" => "List local knowledge".to_string(),
        other if other.starts_with("knowledge_") => {
            let action = &other["knowledge_".len()..].replace('_', " ");
            let detail = first_nonempty(args, &["query", "title", "path", "id"]);
            if detail.is_empty() {
                format!("Knowledge {action}")
            } else {
                format!("Knowledge {action}: {}", truncate_ellipsis(&detail, 80))
            }
        }

        // Artifacts & spans
        "search_tool_artifact" => {
            if let Some(arr) = args
                .get("searches")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                format!("Search {} saved tool results", arr.len())
            } else {
                let q = get_trimmed(args, "query");
                if q.is_empty() {
                    "Search saved tool result".to_string()
                } else {
                    format!("Search saved tool result: {q}")
                }
            }
        }
        "read_tool_artifact" => {
            if let Some(arr) = args
                .get("reads")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                format!("Read {} saved tool results", arr.len())
            } else {
                "Read saved tool result".to_string()
            }
        }
        "read_artifact" => {
            let target = first_nonempty(args, &["name", "key", "artifact_id", "path", "id"]);
            if target.is_empty() {
                "Read artifact".to_string()
            } else {
                format!("Read artifact: {}", truncate_ellipsis(&target, 80))
            }
        }
        "store_artifact" => {
            let target = first_nonempty(args, &["name", "key", "path", "title"]);
            if target.is_empty() {
                "Store artifact".to_string()
            } else {
                format!("Store artifact: {}", truncate_ellipsis(&target, 80))
            }
        }
        "list_artifacts" => "List artifacts".to_string(),
        "recall_span" => {
            let q = first_nonempty(args, &["query", "span_id", "id"]);
            if q.is_empty() {
                "Recall transcript span".to_string()
            } else {
                format!("Recall span: {}", truncate_ellipsis(&q, 80))
            }
        }

        // Skills
        "search_skills" => {
            let q = get_trimmed(args, "query");
            if q.is_empty() {
                "Search skills".to_string()
            } else {
                format!("Searched skills: {}", truncate_chars(&q, 80))
            }
        }
        "load_skill" => {
            let skill = first_nonempty(args, &["skill_id", "skill", "name"]);
            let skill = if skill.is_empty() {
                "?"
            } else {
                skill.as_str()
            };
            format!("Loaded skill: {skill}")
        }
        "read_skill_resource" | "skills_read" => {
            let skill = first_nonempty(args, &["skill_id", "skill", "name"]);
            let raw_res = first_nonempty(args, &["resource", "path"]);
            let mut resource = truncate_chars(&raw_res, 100);
            if !skill.is_empty() {
                let prefix = format!("skill://{skill}/");
                if let Some(stripped) = resource.strip_prefix(&prefix) {
                    resource = stripped.to_string();
                }
            }
            match (skill.is_empty(), resource.is_empty()) {
                (false, false) => format!("Read {skill}: {resource}"),
                (false, true) => format!("Read skill: {skill}"),
                (true, false) => format!("Read skill resource: {resource}"),
                (true, true) => "Read skill resource".to_string(),
            }
        }
        "request_skill_install" => {
            let cid = first_nonempty(args, &["catalog_id", "skill_id", "name"]);
            let cid = if cid.is_empty() { "?" } else { cid.as_str() };
            format!("Installed skill: {cid}")
        }
        "skills_list" => "List available skills".to_string(),

        // Conversation references & compaction
        "list_conversations" => {
            let kw = first_nonempty(args, &["keyword", "query"]);
            if kw.is_empty() {
                "List conversations".to_string()
            } else {
                format!("List conversations matching \"{kw}\"")
            }
        }
        "get_conversation" => {
            let title = get_trimmed(args, "_conv_title");
            if !title.is_empty() {
                format!("Read conversation \"{title}\"")
            } else {
                let cid = get_trimmed(args, "conversation_id");
                if cid.is_empty() {
                    "Read conversation".to_string()
                } else {
                    format!("Read conversation {}", truncate_chars(&cid, 8))
                }
            }
        }
        "compact_context" => "Compacting context…".to_string(),

        // Image / video / audio generation & inspection
        "generate_image" => {
            let raw = get_trimmed(args, "prompt");
            let prompt = if raw.is_empty() {
                "…".to_string()
            } else {
                truncate_ellipsis(&raw, 2000)
            };
            extra.insert("imagePrompt".to_string(), Value::String(prompt.clone()));
            format!("Generating: {prompt}")
        }
        "generate_video" => {
            let prompt = get_trimmed(args, "prompt");
            if prompt.is_empty() {
                "Generate video".to_string()
            } else {
                format!("Generate video: {}", truncate_ellipsis(&prompt, 80))
            }
        }
        "generate_audio_stem" => {
            let prompt = first_nonempty(args, &["prompt", "description", "kind"]);
            if prompt.is_empty() {
                "Generate audio stem".to_string()
            } else {
                format!("Generate audio: {}", truncate_ellipsis(&prompt, 80))
            }
        }
        "inspect_image" => {
            let path = first_nonempty(args, &["path", "image"]);
            let base = path_basename(&path);
            let shown = if base.is_empty() {
                if path.is_empty() {
                    "?".to_string()
                } else {
                    path
                }
            } else {
                base
            };
            let mut ops = Vec::new();
            let has_crop = args.get("crop").is_some_and(|v| !v.is_null());
            if has_crop {
                ops.push("crop".to_string());
            }
            if let Some(z) = args
                .get("zoom")
                .filter(|v| !has_crop && is_truthy(Some(*v)))
            {
                let zf = match z {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                };
                match zf {
                    Some(v) => ops.push(format!("{}×", format_zoom(v))),
                    None => ops.push("zoom".to_string()),
                }
            }
            if let Some(rot) = args.get("rotate").filter(|v| is_truthy(Some(*v))) {
                ops.push(format!("{}°", value_to_py_str(rot)));
            }
            if is_truthy(args.get("grid")) {
                ops.push("grid".to_string());
            }
            if ops.is_empty() {
                shown
            } else {
                format!("{shown} — {}", ops.join(", "))
            }
        }
        "inspect_video" => {
            let path = first_nonempty(args, &["path", "video"]);
            let base = path_basename(&path);
            let shown = if base.is_empty() {
                if path.is_empty() {
                    "?".to_string()
                } else {
                    path
                }
            } else {
                base
            };
            let start = args.get("start").filter(|v| !v.is_null());
            let end = args.get("end").filter(|v| !v.is_null());
            if start.is_some() || end.is_some() {
                let s = start
                    .map(clock_hms)
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "00:00".to_string());
                let e = end
                    .map(clock_hms)
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "end".to_string());
                format!("{shown} — {s}–{e}")
            } else {
                shown
            }
        }

        // Motion video & cinema
        "motion_video_env_check" => {
            let install = args
                .get("install")
                .map(|v| is_truthy(Some(v)))
                .unwrap_or(true);
            if install {
                "Check the render environment".to_string()
            } else {
                "Check the render environment (no install)".to_string()
            }
        }
        "motion_video_storyboard_check" => {
            let scenes = path_basename(&get_trimmed(args, "scenes_path"));
            let srt = path_basename(&get_trimmed(args, "srt_path"));
            let mut d = "Validate storyboard".to_string();
            if !scenes.is_empty() {
                d.push_str(&format!(": {scenes}"));
            }
            if !srt.is_empty() {
                d.push_str(&format!(" vs {srt}"));
            }
            d
        }
        "motion_video_check" => {
            let scene = path_basename(&get_trimmed(args, "project_dir"));
            if scene.is_empty() {
                "Run static gates".to_string()
            } else {
                format!("Static gates: {scene}")
            }
        }
        "motion_video_render" => {
            let scene = path_basename(&get_trimmed(args, "project_dir"));
            let out_f = path_basename(&get_trimmed(args, "output"));
            let quality = args
                .get("quality")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("standard")
                .trim();
            let mut d = "Render".to_string();
            if !scene.is_empty() {
                d.push_str(&format!(" {scene}"));
            }
            if !out_f.is_empty() {
                d.push_str(&format!(" → {out_f}"));
            }
            d.push_str(&format!(" ({quality})"));
            d
        }
        "motion_video_probe" => {
            let target = path_basename(&get_trimmed(args, "path"));
            if target.is_empty() {
                "Probe media file".to_string()
            } else {
                format!("Probe {target}")
            }
        }
        "motion_video_concat" => {
            let n = args
                .get("inputs")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let out_f = path_basename(&get_trimmed(args, "output"));
            let mut d = format!("Concat {n} scene{}", if n != 1 { "s" } else { "" });
            if !out_f.is_empty() {
                d.push_str(&format!(" → {out_f}"));
            }
            d
        }
        "motion_video_narrate" => {
            let out_dir = path_basename(&get_trimmed(args, "out_dir"));
            let alignment = args
                .get("alignment")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("loose")
                .trim();
            let mut d = "Narrate scenes".to_string();
            if !out_dir.is_empty() {
                d.push_str(&format!(" → {out_dir}/"));
            }
            if alignment != "loose" {
                d.push_str(&format!(" ({alignment})"));
            }
            d
        }
        "motion_video_mux" => {
            let out_f = path_basename(&get_trimmed(args, "output"));
            if out_f.is_empty() {
                "Mux narration + video".to_string()
            } else {
                format!("Mux narration → {out_f}")
            }
        }
        other if other.starts_with("motion_") => {
            let label = humanize_tool_name(other);
            let target = first_nonempty(args, &["output", "path", "project_dir"]);
            if target.is_empty() {
                label
            } else {
                format!("{label}: {}", path_basename(&target))
            }
        }
        other if other.starts_with("cinema_") => {
            let label = match other {
                "cinema_analyze_reference" => "Analyze cinema reference",
                "cinema_lock_anchor" => "Lock cinema anchor",
                "cinema_prepare_first_frame" => "Prepare first frame",
                "cinema_check_clip" => "Check cinema clip",
                "cinema_retime_clip" => "Retime cinema clip",
                "cinema_render_cutlist" => "Render cutlist",
                "cinema_compare_versions" => "Compare cinema versions",
                "cinema_audio_analyze" => "Analyze audio",
                "cinema_score_render" => "Render score",
                "cinema_cost_quote" => "Estimate cinema cost",
                "cinema_taste_summary" => "Cinema taste summary",
                "cinema_blender_render" => "Render Blender scene",
                _ => "",
            };
            let head = if label.is_empty() {
                humanize_tool_name(other)
            } else {
                label.to_string()
            };
            let target = first_nonempty(args, &["path", "clip_path", "output", "shot_id", "name"]);
            if target.is_empty() {
                head
            } else {
                let shown = if target.contains('/') {
                    path_basename(&target)
                } else {
                    truncate_ellipsis(&target, 60)
                };
                format!("{head}: {shown}")
            }
        }

        // Produce / deliverables / slides
        "produce_video" => {
            let topic = get_trimmed(args, "topic");
            if topic.is_empty() {
                "Produce video".to_string()
            } else {
                format!("Produce video: {}", truncate_chars(&topic, 80))
            }
        }
        "produce_report" => {
            let topic = get_trimmed(args, "topic");
            let depth = args
                .get("depth")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("standard")
                .trim();
            let mut d = if topic.is_empty() {
                "Research report".to_string()
            } else {
                format!("Research report: {}", truncate_chars(&topic, 80))
            };
            if depth != "standard" {
                d.push_str(&format!(" ({depth})"));
            }
            d
        }
        "produce_slides" | "slides_workshop" => {
            let topic = get_trimmed(args, "topic");
            let style = get_trimmed(args, "style");
            let mut d = if topic.is_empty() {
                "Produce slides".to_string()
            } else {
                format!("Produce slides: {}", truncate_chars(&topic, 80))
            };
            if !style.is_empty() {
                d.push_str(&format!(" ({})", truncate_chars(&style, 30)));
            }
            d
        }
        "produce_research" => {
            let dir = get_trimmed(args, "direction");
            if dir.is_empty() {
                "Research ideas".to_string()
            } else {
                format!("Research ideas: {}", truncate_chars(&dir, 80))
            }
        }
        "edit_slides" => {
            let page = args.get("page").filter(|v| is_truthy(Some(*v)));
            let instr = get_trimmed(args, "instruction");
            let mut d = match page {
                Some(p) => format!("Edit slide {}", value_to_py_str(p)),
                None => "Edit a slide".to_string(),
            };
            if !instr.is_empty() {
                d.push_str(&format!(": {}", truncate_chars(&instr, 60)));
            }
            d
        }
        "edit_video" => {
            let scene = args.get("scene").filter(|v| is_truthy(Some(*v)));
            let instr = get_trimmed(args, "instruction");
            let mut d = match scene {
                Some(s) => format!("Edit video scene {}", value_to_py_str(s)),
                None => "Edit video".to_string(),
            };
            if !instr.is_empty() {
                d.push_str(&format!(": {}", truncate_chars(&instr, 60)));
            }
            d
        }
        "patch_slides" => match args.get("page").filter(|v| is_truthy(Some(*v))) {
            Some(p) => format!("Patch slide {}", value_to_py_str(p)),
            None => "Patch slides".to_string(),
        },
        "restyle_slides" => {
            let theme = get_trimmed(args, "theme");
            if theme.is_empty() {
                "Restyle deck".to_string()
            } else {
                format!("Restyle deck: {}", truncate_chars(&theme, 40))
            }
        }
        "revert_slides" => "Revert deck to a previous version".to_string(),
        "revert_video" => "Revert video scene edit".to_string(),
        other if other.starts_with("produce_") => {
            let head = humanize_tool_name(other);
            let topic = first_nonempty(args, &["topic", "direction", "title", "name"]);
            if topic.is_empty() {
                head
            } else {
                format!("{head}: {}", truncate_ellipsis(&topic, 80))
            }
        }

        // Paper & research
        "paper_build" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("compile")
                .trim();
            let mut d = if action == "compile" {
                "Compile paper".to_string()
            } else {
                "Paper build diagnostics".to_string()
            };
            let path = get_trimmed(args, "path");
            if !path.is_empty() {
                d.push_str(&format!(": {}", truncate_chars(&path, 60)));
            }
            d
        }
        "paper_layout" => "Paper page budget".to_string(),
        "paper_cite_search" | "paper_search" => {
            let q = get_trimmed(args, "query");
            if q.is_empty() {
                "Citation search".to_string()
            } else {
                format!("Citation search: {}", truncate_chars(&q, 60))
            }
        }
        "paper_cite_insert" | "paper_cite" => {
            let r = first_nonempty(args, &["anchor", "reference", "key"]);
            if r.is_empty() {
                "Insert citation".to_string()
            } else {
                format!("Insert citation: {}", truncate_chars(&r, 50))
            }
        }
        "paper_read" => {
            let target = first_nonempty(args, &["path", "paper_id", "arxiv_id", "title"]);
            if target.is_empty() {
                "Read paper".to_string()
            } else {
                format!("Read paper: {}", truncate_ellipsis(&target, 60))
            }
        }
        "paper_citation_audit" => "Audit paper citations".to_string(),
        "paper_check" => "Run paper quality checks".to_string(),
        "paper_review" => "Review paper".to_string(),
        "paper_scaffold" => "Scaffold paper structure".to_string(),
        "paper_propose_edits" => "Propose paper edits".to_string(),
        "paper_import_arxiv" => {
            let r = first_nonempty(args, &["arxiv_id", "url"]);
            if r.is_empty() {
                "Import arXiv paper".to_string()
            } else {
                format!("Import arXiv: {}", truncate_chars(&r, 60))
            }
        }
        "research_search" => {
            let q = first_nonempty(args, &["query", "topic", "direction"]);
            if q.is_empty() {
                "Search research literature".to_string()
            } else {
                format!("Research search: {}", truncate_ellipsis(&q, 80))
            }
        }
        "research_status" => "Check research status".to_string(),

        // Resource fabric tools
        "resource_query" => {
            let q = first_nonempty(args, &["query", "kind", "scope", "resource"]);
            if q.is_empty() {
                "Query resources".to_string()
            } else {
                format!("Query resources: {}", truncate_ellipsis(&q, 80))
            }
        }
        "resource_storage" => {
            let op = first_nonempty(args, &["action", "op", "path", "target"]);
            if op.is_empty() {
                "Resource storage".to_string()
            } else {
                format!("Resource storage: {}", truncate_ellipsis(&op, 80))
            }
        }
        "resource_change" => {
            let op = first_nonempty(args, &["action", "op", "target", "resource"]);
            if op.is_empty() {
                "Update resource".to_string()
            } else {
                format!("Update resource: {}", truncate_ellipsis(&op, 80))
            }
        }
        "resource_execute" => {
            let cmd = first_nonempty(args, &["command", "action", "target"]);
            if cmd.is_empty() {
                "Execute on resource".to_string()
            } else {
                format!("Resource execute: {}", truncate_ellipsis(&cmd, 80))
            }
        }
        other if other.starts_with("resource_") => {
            let head = humanize_tool_name(other);
            let detail = first_nonempty(args, &["query", "action", "path", "target", "name"]);
            if detail.is_empty() {
                head
            } else {
                format!("{head}: {}", truncate_ellipsis(&detail, 80))
            }
        }

        // Local model serving
        "local_serve_prepare" => {
            let base = path_basename(&get_trimmed(args, "model_path"));
            if base.is_empty() {
                "Inspect local model".to_string()
            } else {
                format!("Inspect local model: {base}")
            }
        }
        "local_serve_deploy" => {
            let base = path_basename(&get_trimmed(args, "model_path"));
            let engine = get_trimmed(args, "engine");
            let mut d = if base.is_empty() {
                "Deploy local model".to_string()
            } else {
                format!("Deploy local model: {base}")
            };
            if !engine.is_empty() {
                d.push_str(&format!(" · {engine}"));
            }
            d
        }
        "local_serve_status" => "Check local deployment status".to_string(),
        "local_serve_list" => "List local deployments".to_string(),
        "local_serve_stop" => "Stop local deployment".to_string(),
        "local_serve_remove" => "Remove local deployment".to_string(),

        _ => return None,
    };
    Some(out)
}

// ── Generic Fallback ─────────────────────────────────────────────────────────

const GENERIC_SUMMARY_KEYS: &[&str] = &[
    "command",
    "query",
    "pattern",
    "path",
    "file_path",
    "url",
    "topic",
    "direction",
    "name",
    "title",
    "question",
    "description",
    "action",
    "target",
    "id",
];

fn is_sensitive_arg_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("token")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("credential")
        || lower.contains("private_key")
        || lower.contains("privatekey")
        || lower.contains("authorization")
        || lower.contains("cookie")
        || lower.contains("access_key")
}

fn format_generic_fallback(tool_name: &str, args: &Map<String, Value>) -> String {
    let label = humanize_tool_name(tool_name);
    for key in GENERIC_SUMMARY_KEYS {
        if let Some(val) = args.get(*key) {
            if let Some(summary) = scalar_arg_summary(val) {
                let safe = if *key == "url" || summary.contains("://") {
                    short_url(&summary, 80)
                } else {
                    one_line(&summary, 80)
                };
                if !safe.is_empty() {
                    return format!("{label}: {safe}");
                }
            }
        }
    }
    // Fallback to first short scalar string/number value in args (never JSON object/array dumps
    // and never sensitive credential/secret/token keys).
    for (key, val) in args {
        if is_sensitive_arg_key(key) {
            continue;
        }
        if let Some(summary) = scalar_arg_summary(val) {
            let safe = if summary.contains("://") {
                short_url(&summary, 80)
            } else {
                one_line(&summary, 80)
            };
            if !safe.is_empty() {
                return format!("{label}: {safe}");
            }
        }
    }
    label
}

fn scalar_arg_summary(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let t = s.trim();
            // Avoid echoing raw JSON blobs as a summary
            if t.is_empty() || t.starts_with('{') || t.starts_with('[') {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
