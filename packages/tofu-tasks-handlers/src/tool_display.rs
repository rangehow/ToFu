//! Pure-Rust tool-display rendering, MCP resource/container/canvas formatting,
//! and multi-root workspace pill resolution (`lib/tasks_pkg/tool_display/`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

use crate::conv_message_builder::{canonical_image_ref, value_to_py_str};
use crate::segments::is_truthy;

// ── _roots ───────────────────────────────────────────────────────────────

pub const FS_TOOLS_FOR_ROOT_PILL: &[&str] = &[
    "read_files",
    "inspect_image",
    "inspect_video",
    "list_dir",
    "search_files",
    "grep_search",
    "find_files",
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
    "run_command",
];

pub fn split_rootname_prefix(path_str: &str) -> (String, String) {
    if path_str.is_empty()
        || path_str.starts_with('/')
        || path_str.starts_with('~')
        || Path::new(path_str).is_absolute()
    {
        return (String::new(), path_str.to_string());
    }
    let Some(ci) = path_str.find(':') else {
        return (String::new(), path_str.to_string());
    };
    let head = &path_str[..ci];
    let head_chars = head.chars().count();
    if head_chars == 0 || head_chars >= 40 {
        return (String::new(), path_str.to_string());
    }
    if let Some(si) = path_str.find('/') {
        if si < ci {
            return (String::new(), path_str.to_string());
        }
    }
    if head_chars == 1 && head.chars().next().is_some_and(|c| c.is_alphabetic()) {
        return (String::new(), path_str.to_string());
    }
    if head.contains('\\') {
        return (String::new(), path_str.to_string());
    }
    let rest = &path_str[ci + 1..];
    (
        head.to_string(),
        if rest.is_empty() {
            ".".to_string()
        } else {
            rest.to_string()
        },
    )
}

pub fn extract_first_path_arg(fn_name: &str, fn_args: &Value) -> String {
    let Some(ao) = fn_args.as_object() else {
        return String::new();
    };
    let get_str = |k: &str| -> String {
        ao.get(k)
            .filter(|v| is_truthy(Some(*v)))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match fn_name {
        "run_command" => get_str("working_dir"),
        "read_files" => {
            if let Some(reads) = ao.get("reads").and_then(Value::as_array) {
                for r in reads {
                    if let Some(ro) = r.as_object() {
                        if let Some(p) = ro
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            return p.to_string();
                        }
                    } else if let Some(s) = r.as_str().filter(|s| !s.is_empty()) {
                        return s.to_string();
                    }
                }
            }
            get_str("path")
        }
        "apply_diff" | "insert_content" | "inspect_image" | "inspect_video" => get_str("path"),
        "edit_file" | "apply_diffs" | "insert_contents" => {
            let batch_path = ao
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(edits) = ao.get("edits").and_then(Value::as_array) {
                for e in edits {
                    if let Some(eo) = e.as_object() {
                        if let Some(p) = eo
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or(batch_path)
                        {
                            return p.to_string();
                        }
                    }
                }
            }
            batch_path.unwrap_or("").to_string()
        }
        "search_files" | "grep_search" | "find_files" => {
            if let Some(searches) = ao.get("searches").and_then(Value::as_array) {
                for s in searches {
                    if let Some(so) = s.as_object() {
                        if let Some(p) = so
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            return p.to_string();
                        }
                    }
                }
            }
            get_str("path")
        }
        _ => get_str("path"),
    }
}

/// Resolve workspace root name from pre-snapshotted `registry_items: [(name, abs_path)]`
/// and `abs_primary` + `abs_raw_path` (computed by Python `os.path.abspath(expanduser)`).
pub fn resolve_tool_root_name_from_snapshot(
    fn_name: &str,
    fn_args: &Value,
    registry_items: &[(String, String)],
    abs_raw_path: &str,
    abs_primary: &str,
) -> String {
    if !FS_TOOLS_FOR_ROOT_PILL.contains(&fn_name) {
        return String::new();
    }
    let raw_path = extract_first_path_arg(fn_name, fn_args);
    let (head, _) = split_rootname_prefix(&raw_path);
    if !head.is_empty() {
        if registry_items.iter().any(|(rn, _)| rn == &head) {
            return head;
        }
        let low = head.to_lowercase();
        for (rn, _) in registry_items {
            if rn.to_lowercase() == low {
                return rn.clone();
            }
        }
        return head;
    }

    if !abs_raw_path.is_empty() {
        let mut best_name = String::new();
        let mut best_len: isize = -1;
        for (rn, abs_root) in registry_items {
            if abs_root.is_empty() {
                continue;
            }
            let prefix = format!("{}/", abs_root.trim_end_matches('/'));
            if abs_raw_path == abs_root || abs_raw_path.starts_with(&prefix) {
                let len = abs_root.chars().count() as isize;
                if len > best_len {
                    best_name = rn.clone();
                    best_len = len;
                }
            }
        }
        if !best_name.is_empty() {
            return best_name;
        }
    }

    if !abs_primary.is_empty() {
        for (rn, abs_root) in registry_items {
            if abs_root == abs_primary {
                return rn.clone();
            }
        }
    }
    String::new()
}

// ── _context pure helpers ────────────────────────────────────────────────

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
const HANDLE_LABEL_CLIP: usize = 80;

pub fn handle_ids(fn_args: &Value) -> Vec<String> {
    let Some(ao) = fn_args.as_object() else {
        return Vec::new();
    };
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

pub fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_ellipsis(&flat, HANDLE_LABEL_CLIP)
}

fn truncate_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ── _mcp ─────────────────────────────────────────────────────────────────

const MCP_RESOURCE_KEYS: &[&str] = &[
    "file_path",
    "path",
    "file_name",
    "name",
    "title",
    "issue_number",
    "pull_number",
    "query",
    "q",
    "keyword",
    "url",
    "branch",
    "doc",
    "app_id",
    "appid",
    "experiment_id_or_name_or_url",
    "experiment_or_url",
    "experiment_id",
    "base_id",
    "experiment_id_or_name",
    "job_id",
    "job_ids",
    "ids",
    "run_id",
    "runid",
    "session_id",
    "pod_name",
    "queue_name",
    "queue",
    "key",
    "template_id",
    "space_id",
    "memory_id",
];

const MCP_CONTAINER_KEYS: &[&str] = &["project_id", "repo", "cluster", "namespace"];
const MCP_SEG_MAX: usize = 40;
const MCP_MODIFIER_KEYS: &[&str] = &["method", "regex", "field", "node_id", "dry_run"];
const MCP_MODIFIER_MAX: usize = 2;
const MCP_MODIFIER_SEG_MAX: usize = 28;

fn km_doc_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/(?:collabpage|page)/(\d+)").expect("valid regex"))
}

fn artifact_ref_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^tool-result:[a-f0-9]{64}$").expect("valid regex"))
}

fn digits_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]+$").expect("valid regex"))
}

pub fn parse_namespaced_mcp_name(fn_name: &str) -> Option<(String, String)> {
    let rest = fn_name.strip_prefix("mcp__")?;
    let sep = rest.find("__")?;
    let server = &rest[..sep];
    let tool = &rest[sep + 2..];
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_string(), tool.to_string()))
}

pub fn doc_cid(val: &Value) -> String {
    if val.is_null() {
        return String::new();
    }
    let raw = value_to_py_str(val);
    let s = raw.trim();
    if let Some(cap) = km_doc_regex().captures(s) {
        return cap[1].to_string();
    }
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        s.to_string()
    } else {
        String::new()
    }
}

pub fn short_project_id(pid: &str, cached_name: Option<&str>) -> String {
    let s = pid.trim();
    if s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Some(name) = cached_name.filter(|n| !n.is_empty()) {
            return truncate_ellipsis(name, MCP_SEG_MAX);
        }
        return format!("{}…{}", &s[..5], &s[s.len() - 4..]);
    }
    s.to_string()
}

pub fn short_doc_id(val: &Value, cached_title: Option<&str>) -> String {
    if val.is_null() {
        return String::new();
    }
    let raw = value_to_py_str(val);
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let cid = doc_cid(val);
    if !cid.is_empty() {
        if let Some(title) = cached_title.filter(|t| !t.is_empty()) {
            return truncate_ellipsis(title, MCP_SEG_MAX);
        }
        return cid;
    }
    s.to_string()
}

pub fn short_job_id(val: &str) -> String {
    let s = val.trim();
    if s.chars().count() > 24 && (s.starts_with("psx") || s.contains('-')) {
        let prefix: String = s.chars().take(8).collect();
        let suffix: String = s
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return format!("{prefix}…{suffix}");
    }
    s.to_string()
}

pub fn render_mcp_arg(
    key: &str,
    val: &Value,
    project_name: Option<&str>,
    doc_title: Option<&str>,
) -> String {
    if val.is_null() {
        return String::new();
    }
    let raw = value_to_py_str(val);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut s = match key {
        "project_id" => short_project_id(trimmed, project_name),
        "doc" => short_doc_id(val, doc_title),
        "job_id" | "app_id" | "appid" | "pod_name" => short_job_id(trimmed),
        "job_ids" | "ids" => {
            let parts: Vec<String> = trimmed
                .split(',')
                .filter(|p| !p.trim().is_empty())
                .map(short_job_id)
                .collect();
            if parts.len() > 2 {
                format!("{}, {} +{} more", parts[0], parts[1], parts.len() - 2)
            } else if !parts.is_empty() {
                parts.join(", ")
            } else {
                trimmed.to_string()
            }
        }
        _ => trimmed.to_string(),
    };
    if matches!(key, "issue_number" | "pull_number") {
        s = format!("#{s}");
    }
    truncate_ellipsis(&s, MCP_SEG_MAX)
}

pub fn render_modifier_chip(key: &str, val: &Value) -> String {
    if val.is_null() || val == &Value::Bool(false) {
        return String::new();
    }
    if key == "dry_run" {
        return "dry-run".to_string();
    }
    let raw = value_to_py_str(val);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let s = truncate_ellipsis(trimmed, MCP_MODIFIER_SEG_MAX);
    if key == "regex" {
        return format!("/{s}/");
    }
    if matches!(key, "field" | "node_id") {
        return format!("{key}={s}");
    }
    s
}

pub fn mcp_modifier_chips(fn_args: &Value, resource: &str) -> Vec<String> {
    let Some(ao) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut chips = Vec::new();
    for key in MCP_MODIFIER_KEYS {
        if let Some(val) = ao.get(*key) {
            let chip = render_modifier_chip(key, val);
            if !chip.is_empty() && chip != resource && !chips.contains(&chip) {
                chips.push(chip);
            }
            if chips.len() >= MCP_MODIFIER_MAX {
                break;
            }
        }
    }
    chips
}

pub fn mcp_arg_suffix(
    fn_args: &Value,
    project_name: Option<&str>,
    doc_title: Option<&str>,
) -> String {
    let Some(ao) = fn_args.as_object() else {
        return String::new();
    };
    let mut container = String::new();
    if ao.contains_key("owner") && ao.contains_key("repo") {
        let owner = ao
            .get("owner")
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        let repo = ao
            .get("repo")
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        container = truncate_ellipsis(&format!("{owner}/{repo}"), MCP_SEG_MAX);
    } else if is_truthy(ao.get("cluster")) && is_truthy(ao.get("namespace")) {
        let cluster = value_to_py_str(ao.get("cluster").unwrap());
        let ns = value_to_py_str(ao.get("namespace").unwrap());
        container = truncate_ellipsis(&format!("{cluster}/{ns}"), MCP_SEG_MAX);
    } else {
        for key in MCP_CONTAINER_KEYS {
            if let Some(v) = ao.get(*key) {
                let rendered = render_mcp_arg(key, v, project_name, doc_title);
                if !rendered.is_empty() {
                    container = rendered;
                    break;
                }
            }
        }
    }

    let mut resource = String::new();
    for key in MCP_RESOURCE_KEYS {
        if let Some(v) = ao.get(*key) {
            let rendered = render_mcp_arg(key, v, project_name, doc_title);
            if !rendered.is_empty() {
                resource = rendered;
                break;
            }
        }
    }

    if !resource.is_empty() {
        if let Some(sect) = ao.get("section_title").and_then(Value::as_str) {
            let trimmed = sect.trim();
            if !trimmed.is_empty() {
                let sect_short = truncate_ellipsis(trimmed, MCP_SEG_MAX);
                resource = format!("{resource} › {sect_short}");
            }
        }
    }

    let chips = mcp_modifier_chips(fn_args, &resource);
    if !chips.is_empty() {
        if resource.is_empty() {
            resource = chips.join(" · ");
        } else {
            let mut parts = Vec::with_capacity(1 + chips.len());
            parts.push(resource);
            parts.extend(chips);
            resource = parts.join(" · ");
        }
    }

    if resource.starts_with('#') && !container.is_empty() && container.contains('/') {
        return format!("{container}{resource}");
    }
    if !resource.is_empty() && !container.is_empty() {
        return format!("{resource} @ {container}");
    }
    if !resource.is_empty() {
        return resource;
    }
    container
}

pub fn mcp_batch_paths(fn_args: &Value) -> Vec<(String, bool)> {
    let Some(ao) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(files) = ao.get("files").and_then(Value::as_array) {
        for f in files {
            if let Some(fo) = f.as_object() {
                if let Some(p) = fo.get("path").filter(|v| is_truthy(Some(*v))) {
                    out.push((value_to_py_str(p), false));
                }
            } else if let Some(s) = f.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push((trimmed.to_string(), false));
                }
            }
        }
    }
    for key in ["delete_paths", "paths"] {
        if let Some(arr) = ao.get(key).and_then(Value::as_array) {
            for p in arr {
                if let Some(s) = p.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        out.push((trimmed.to_string(), true));
                    }
                }
            }
        }
    }
    out
}

pub fn llm_experiment_id(value: &Value, policy: &Value) -> String {
    if value.is_boolean() || (!value.is_string() && !value.is_i64() && !value.is_u64()) {
        return String::new();
    }
    let raw = value_to_py_str(value);
    let text = raw.trim();
    if text.chars().count() > 512 {
        return String::new();
    }
    if digits_regex().is_match(text) {
        if text.chars().any(|c| c != '0') {
            return text.to_string();
        }
        return String::new();
    }
    if text
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '\\' | '<' | '>' | '"' | '\''))
    {
        return String::new();
    }
    let Ok(parsed) = Url::parse(text) else {
        return String::new();
    };
    let origin = policy
        .get("origin")
        .and_then(Value::as_str)
        .unwrap_or("https://model.internal.example.com");
    let netloc = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => return String::new(),
    };
    let actual_origin = format!("{}://{netloc}", parsed.scheme());
    if actual_origin != origin || parsed.query().is_some() || parsed.fragment().is_some() {
        return String::new();
    }
    let pat = policy
        .get("canvasPathPattern")
        .and_then(Value::as_str)
        .unwrap_or(r"^/user/modelManage/experimentalTaskDetail/([0-9]+)(?:/[0-9]+/[0-9]+)?/?$");
    let Ok(re) = Regex::new(pat) else {
        return String::new();
    };
    if let Some(cap) = re.captures(parsed.path()) {
        if let Some(m) = cap.get(1) {
            return llm_experiment_id(&Value::String(m.as_str().to_string()), policy);
        }
    }
    String::new()
}

pub fn llm_complete_retained_evidence(
    evidence: &Value,
    policy: &Value,
    retained_source: bool,
) -> bool {
    let Some(eo) = evidence.as_object() else {
        return false;
    };
    let Some(required) = policy
        .get("singleItemWrapper")
        .and_then(|w| w.get("retainedSourceEvidence"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    for (k, expected) in required {
        if !retained_source && k == "projectionKind" {
            continue;
        }
        if eo.get(k) != Some(expected) {
            return false;
        }
    }
    let cov = eo.get("sourceCoverage").and_then(Value::as_str);
    if !matches!(cov, Some("unknown") | Some("complete")) {
        return false;
    }
    if retained_source {
        let Some(aref) = eo.get("artifactRef").and_then(Value::as_str) else {
            return false;
        };
        if !artifact_ref_regex().is_match(aref) {
            return false;
        }
        for k in ["evidenceId", "resultId"] {
            if !eo
                .get(k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                return false;
            }
        }
    }
    !is_truthy(eo.get("error"))
        && eo.get("isError") != Some(&Value::Bool(true))
        && eo.get("ok") != Some(&Value::Bool(false))
        && eo.get("success") != Some(&Value::Bool(false))
        && eo.get("dry_run") != Some(&Value::Bool(true))
}

fn rejected_envelope(env: &Value) -> bool {
    let Some(eo) = env.as_object() else {
        return true;
    };
    eo.get("ok") == Some(&Value::Bool(false))
        || is_truthy(eo.get("error"))
        || eo.get("isError") == Some(&Value::Bool(true))
        || eo.get("success") == Some(&Value::Bool(false))
        || eo.get("dry_run") == Some(&Value::Bool(true))
        || eo.get("truncated") == Some(&Value::Bool(true))
        || matches!(
            eo.get("status").and_then(Value::as_str),
            Some("error" | "failed" | "cancelled" | "canceled" | "partial")
        )
}

pub fn llm_successful_result(
    value: &Value,
    tool_result_evidence: Option<&Value>,
    policy: &Value,
) -> Map<String, Value> {
    if let Some(ev) = tool_result_evidence {
        if !ev.is_null() && !llm_complete_retained_evidence(ev, policy, false) {
            return Map::new();
        }
    }
    let parsed_owned: Value;
    let mut cur = value;
    if let Some(s) = value.as_str() {
        let limit = policy
            .get("limits")
            .and_then(|l| l.get("serializedChars"))
            .and_then(Value::as_u64)
            .unwrap_or(65536) as usize;
        if s.chars().count() > limit {
            return Map::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(s) else {
            return Map::new();
        };
        parsed_owned = v;
        cur = &parsed_owned;
    }
    let Some(mut obj) = cur.as_object() else {
        return Map::new();
    };
    if obj.contains_key("items") {
        let Some(wrapper) = policy.get("singleItemWrapper").and_then(Value::as_object) else {
            return Map::new();
        };
        let expected_keys: HashSet<&str> = wrapper
            .get("keys")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let actual_keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
        if actual_keys != expected_keys {
            return Map::new();
        }
        let sum = obj.get("summary").and_then(Value::as_str).unwrap_or("");
        let exp_sum = wrapper.get("summary").and_then(Value::as_str).unwrap_or("");
        let exp_ret = wrapper
            .get("retainedSourceSummary")
            .and_then(Value::as_str)
            .unwrap_or("");
        let summary_ok = sum == exp_sum
            || (sum == exp_ret
                && tool_result_evidence
                    .is_some_and(|ev| llm_complete_retained_evidence(ev, policy, true)));
        let item_count = wrapper
            .get("itemCount")
            .and_then(Value::as_u64)
            .unwrap_or(1) as usize;
        let Some(items) = obj.get("items").and_then(Value::as_array) else {
            return Map::new();
        };
        if !summary_ok || items.len() != item_count {
            return Map::new();
        }
        let Some(first) = items[0].as_object() else {
            return Map::new();
        };
        cur = &items[0];
        obj = first;
    }

    if rejected_envelope(cur) {
        return Map::new();
    }
    let data = if obj.get("ok") == Some(&Value::Bool(true)) {
        obj.get("data")
    } else if obj.get("success") == Some(&Value::Bool(true)) {
        Some(cur)
    } else {
        None
    };
    match data {
        Some(d) if !rejected_envelope(d) => d.as_object().cloned().unwrap_or_default(),
        _ => Map::new(),
    }
}

pub fn llm_canvas_display(
    fn_name: &str,
    fn_args: &Value,
    tool_content: Option<&Value>,
    tool_result_evidence: Option<&Value>,
    policy: &Value,
) -> (Option<String>, Map<String, Value>) {
    let Some((server, tool)) = parse_namespaced_mcp_name(fn_name) else {
        return (None, Map::new());
    };
    let policy_server = policy
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or("llm");
    let tool_prefix = policy
        .get("toolPrefix")
        .and_then(Value::as_str)
        .unwrap_or("experiment_");
    if server != policy_server || !tool.starts_with(tool_prefix) {
        return (None, Map::new());
    }
    let Some(ao) = fn_args.as_object() else {
        return (None, Map::new());
    };
    let origin = policy
        .get("origin")
        .and_then(Value::as_str)
        .unwrap_or("https://model.internal.example.com");
    let prefix = policy
        .get("canvasPathPrefix")
        .and_then(Value::as_str)
        .unwrap_or("/user/modelManage/experimentalTaskDetail/");
    let canvas_base = format!("{origin}{prefix}");

    let null_val = Value::Null;
    let result = llm_successful_result(
        tool_content.unwrap_or(&null_val),
        tool_result_evidence,
        policy,
    );
    let mut result_id = result
        .get("experimentId")
        .map(|v| llm_experiment_id(v, policy))
        .unwrap_or_default();
    if ao.get("dry_run") == Some(&Value::Bool(true)) {
        result_id.clear();
    }
    if let Some(url_keys) = policy.get("resultUrlKeys").and_then(Value::as_array) {
        for uk in url_keys.iter().filter_map(Value::as_str) {
            if let Some(v) = result.get(uk) {
                if llm_experiment_id(v, policy) != result_id {
                    result_id.clear();
                    break;
                }
            }
        }
    }
    let input_keys: Vec<&str> = policy
        .get("inputKeys")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let key = input_keys
        .into_iter()
        .find(|k| ao.get(*k).is_some_and(|v| !v.is_null()));
    let fork = policy
        .get("forkTools")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(tool.as_str())));

    let mut links = Map::new();
    let label_and_link =
        |val: &Value, resolved: &str, links_map: &mut Map<String, Value>| -> String {
            let input_id = llm_experiment_id(val, policy);
            let arg_val = if !input_id.is_empty() {
                Value::String(input_id.clone())
            } else {
                val.clone()
            };
            let label = render_mcp_arg("experiment_id", &arg_val, None, None);
            let eid = if !input_id.is_empty() {
                input_id.as_str()
            } else {
                resolved
            };
            if !eid.is_empty() && !label.is_empty() {
                links_map.insert(label.clone(), Value::String(format!("{canvas_base}{eid}")));
            }
            label
        };

    let mut resource = String::new();
    if let Some(k) = key {
        let raw_v = ao.get(k).unwrap();
        let values: Vec<Value> = if k == "ids" {
            value_to_py_str(raw_v)
                .split(',')
                .map(|s| Value::String(s.to_string()))
                .collect()
        } else {
            vec![raw_v.clone()]
        };
        let resolved_for_single = if !fork && values.len() == 1 {
            result_id.as_str()
        } else {
            ""
        };
        let labels: Vec<String> = values
            .iter()
            .take(2)
            .map(|v| label_and_link(v, resolved_for_single, &mut links))
            .filter(|s| !s.is_empty())
            .collect();
        resource = labels.join(", ");
        if values.len() > 2 {
            resource.push_str(&format!(" +{} more", values.len() - 2));
        }
    }
    if key.is_none() && !result_id.is_empty() {
        let rname = result
            .get("experimentName")
            .filter(|v| v.is_string() || v.is_i64() || v.is_u64())
            .filter(|v| is_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| Value::String(result_id.clone()));
        resource = label_and_link(&rname, &result_id, &mut links);
    }
    if fork {
        let source = resource.clone();
        let source_links = links.clone();
        links.clear();
        if !source.is_empty() {
            resource = format!("source: {source}");
            for (lbl, href) in source_links {
                links.insert(format!("source: {lbl}"), href);
            }
        }
        let raw_new = if !result_id.is_empty() {
            result.get("experimentName")
        } else {
            ao.get("name")
        };
        let new_val = raw_new
            .filter(|v| v.is_string() || v.is_i64() || v.is_u64())
            .filter(|v| is_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| Value::String(result_id.clone()));
        let mut new_label = render_mcp_arg("name", &new_val, None, None);
        if !new_label.is_empty() {
            new_label = format!("new: {new_label}");
            resource = if !resource.is_empty() {
                format!("{new_label} @ {resource}")
            } else {
                new_label.clone()
            };
            if !result_id.is_empty() {
                links.insert(
                    new_label,
                    Value::String(format!("{canvas_base}{result_id}")),
                );
            }
        }
    }
    let chips = mcp_modifier_chips(fn_args, &resource);
    if !chips.is_empty() {
        let mut parts = Vec::new();
        if !resource.is_empty() {
            parts.push(resource);
        }
        parts.extend(chips);
        resource = parts.join(" · ");
    }
    let suffix = if resource.is_empty() {
        None
    } else {
        Some(resource)
    };
    (suffix, links)
}

pub fn compose_mcp_display(
    fn_name: &str,
    fn_args: &Value,
    tool_content: Option<&Value>,
    tool_result_evidence: Option<&Value>,
    project_name: Option<&str>,
    doc_title: Option<&str>,
    policy: &Value,
) -> (String, bool) {
    let head = match parse_namespaced_mcp_name(fn_name) {
        Some((server, tool)) => format!("{server}/{tool}"),
        None => fn_name.to_string(),
    };
    let batch_paths = mcp_batch_paths(fn_args);
    if !batch_paths.is_empty() {
        let n = batch_paths.len();
        let lines = batch_paths
            .iter()
            .map(|(p, is_del)| format!("• {}{p}", if *is_del { "− " } else { "" }))
            .collect::<Vec<_>>()
            .join("\n");
        let container = fn_args
            .as_object()
            .and_then(|ao| {
                if is_truthy(ao.get("owner")) && is_truthy(ao.get("repo")) {
                    Some(format!(
                        "{}/{}",
                        value_to_py_str(ao.get("owner").unwrap()),
                        value_to_py_str(ao.get("repo").unwrap())
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let scope = if container.is_empty() {
            String::new()
        } else {
            format!(" @ {container}")
        };
        let plural = if n != 1 { "s" } else { "" };
        return (format!("{head} — {n} file{plural}{scope}:\n{lines}"), true);
    }

    let (canvas_suffix, _) =
        llm_canvas_display(fn_name, fn_args, tool_content, tool_result_evidence, policy);
    let suffix = canvas_suffix.unwrap_or_else(|| mcp_arg_suffix(fn_args, project_name, doc_title));
    if suffix.is_empty() {
        (head, false)
    } else {
        (format!("{head} — {suffix}"), false)
    }
}

// ── _renderers ───────────────────────────────────────────────────────────

pub fn short_url(url_str: &str, max_len: usize) -> String {
    let parsed = match Url::parse(url_str) {
        Ok(u) => u,
        Err(_) => {
            // Match urllib.parse.urlparse tolerance for scheme-less URLs
            if let Some(rest) = url_str.strip_prefix("//") {
                let (host, path) = match rest.find('/') {
                    Some(i) => (&rest[..i], &rest[i..]),
                    None => (rest, ""),
                };
                return format_host_path(host, path, max_len);
            }
            return take_chars(url_str, max_len);
        }
    };
    let host = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => String::new(),
    };
    format_host_path(&host, parsed.path(), max_len)
}

fn format_host_path(host: &str, raw_path: &str, max_len: usize) -> String {
    let path = raw_path.trim_end_matches('/');
    if path.is_empty() || path == "/" {
        return host.to_string();
    }
    let short = format!("{host}{path}");
    if short.chars().count() <= max_len {
        return short;
    }
    let avail = max_len
        .saturating_sub(host.chars().count())
        .saturating_sub(1);
    if avail > 5 {
        let prefix: String = path.chars().take(avail).collect();
        return format!("{host}{prefix}…");
    }
    host.to_string()
}

fn mv_base(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or("").to_string()
}

fn clock_hms(val: &Value) -> String {
    let f = match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(f) = f else {
        return String::new();
    };
    if !f.is_finite() {
        return String::new();
    }
    let secs = (f as i64).max(0) as u64;
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    }
}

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
        "channel_send" => Some("Send a channel message"),
        "channel_configure_thread" => Some("Configure a channel thread"),
        "channel_subscribe" => Some("Subscribe a conversation to a thread"),
        "channel_unsubscribe" => Some("Unsubscribe a conversation from a thread"),
        "channel_outbox" => Some("Read the channel outbox"),
        "channel_outbox_approve" => Some("Decide a channel draft"),
        _ => None,
    }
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

fn format_py_g(x: f64) -> String {
    // Match Python's `f'{float(z):g}'` for zoom values (e.g. 2.0 -> "2", 1.5 -> "1.5").
    if x.fract() == 0.0 && x.abs() < 1e6 {
        format!("{}", x as i64)
    } else {
        let s = format!("{x:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Dispatch any of the pure built-in tool display renderers.
/// `family` is one of: `web_search`, `knowledge`, `tool_search`, `execute`, `fetch_url`,
/// `server_download`, `memory`, `skills`, `conv_ref`, `brain`, `artifact`, `todo`,
/// `local_serve`, `scheduler`, `desktop`, `swarm`, `compact`, `image_gen`, `inspect_image`,
/// `inspect_video`, `motion_video`, `produce`, `paper_build`, `search_settings`,
/// `human_guidance`, `workflow`.
pub fn render_tool_display(family: &str, fn_name: &str, fn_args: &Value) -> (String, Value) {
    let empty_map = Map::new();
    let args = fn_args.as_object().unwrap_or(&empty_map);
    let get_trimmed = |k: &str| -> String {
        args.get(k)
            .filter(|v| is_truthy(Some(*v)))
            .map(value_to_py_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };

    match family {
        "web_search" => {
            if let Some(queries) = args.get("queries").and_then(Value::as_array) {
                if !queries.is_empty() {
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
                    let n = full_list.len();
                    if n == 1 {
                        return (
                            full_list[0].clone(),
                            json!({"toolName": "web_search", "_batchQueries": full_list}),
                        );
                    }
                    let lines = full_list
                        .iter()
                        .map(|q| format!("• {q}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let display = format!("{n} searches:\n{lines}");
                    return (
                        display.clone(),
                        json!({
                            "toolName": "web_search",
                            "_display_query": display,
                            "_batchQueries": full_list,
                        }),
                    );
                }
            }
            let query = args.get("query").map(value_to_py_str).unwrap_or_default();
            (query, json!({"toolName": "web_search"}))
        }
        "knowledge" => {
            let q = get_trimmed("query");
            let display = if q.is_empty() {
                "Searching local knowledge".to_string()
            } else {
                format!("Searching local knowledge: {q}")
            };
            (display, json!({"toolName": fn_name}))
        }
        "tool_search" => {
            let mut q = get_trimmed("query");
            let ns = get_trimmed("namespace");
            if !ns.is_empty() {
                q = if q.is_empty() {
                    ns
                } else {
                    format!("{q} · {ns}")
                };
            }
            let display = if q.is_empty() {
                "Tool Search".to_string()
            } else {
                q
            };
            (display, json!({"toolName": "search_tools"}))
        }
        "execute" => {
            let prog_key = if fn_name == "execute_program" {
                "code"
            } else {
                "program"
            };
            let label = if args
                .get(prog_key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                "Programmatic tool call".to_string()
            } else {
                let calls: Vec<&Value> = match args.get("calls") {
                    Some(Value::Object(_)) => vec![args.get("calls").unwrap()],
                    Some(Value::Array(arr)) => arr.iter().collect(),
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
                            names.push(value_to_py_str(nv));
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
            };
            (
                label,
                json!({"toolName": fn_name, "_hiddenToolAdapter": true}),
            )
        }
        "fetch_url" => {
            if let Some(urls) = args.get("urls").and_then(Value::as_array) {
                if !urls.is_empty() {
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
                    let n = full_list.len();
                    if n == 1 {
                        let target_url = full_list[0].clone();
                        let is_pdf = target_url
                            .to_lowercase()
                            .trim_end_matches('/')
                            .ends_with(".pdf");
                        let short = short_url(&target_url, 60);
                        let dq = format!("{}{short}", if is_pdf { "PDF " } else { "" });
                        return (
                            target_url,
                            json!({
                                "toolName": "fetch_url",
                                "_display_query": dq,
                                "_batchUrls": full_list,
                            }),
                        );
                    }
                    let lines = full_list
                        .iter()
                        .map(|u| format!("• {u}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let display = format!("{n} URLs:\n{lines}");
                    return (
                        display.clone(),
                        json!({
                            "toolName": "fetch_url",
                            "_display_query": display,
                            "_batchUrls": full_list,
                        }),
                    );
                }
            }
            let target_url = args.get("url").map(value_to_py_str).unwrap_or_default();
            let is_pdf = target_url
                .to_lowercase()
                .trim_end_matches('/')
                .ends_with(".pdf");
            let short = short_url(&target_url, 60);
            let dq = format!("{}{short}", if is_pdf { "PDF " } else { "" });
            (
                target_url,
                json!({"toolName": "fetch_url", "_display_query": dq}),
            )
        }
        "server_download" => {
            let target_url = get_trimmed("url");
            let short = if target_url.is_empty() {
                String::new()
            } else {
                short_url(&target_url, 60)
            };
            let dq = if short.is_empty() {
                "Download URL to server".to_string()
            } else {
                format!("Download to server: {short}")
            };
            let disp = if target_url.is_empty() {
                dq.clone()
            } else {
                target_url
            };
            (
                disp,
                json!({
                    "toolName": "fetch_url",
                    "_display_query": dq,
                    "_serverDownload": true,
                }),
            )
        }
        "memory" => {
            let display = match fn_name {
                "read_working_facts" => "Reading working facts and source versions".to_string(),
                "record_working_fact" => {
                    let txt = args.get("text").map(value_to_py_str).unwrap_or_default();
                    format!("Recording working fact: {}", take_chars(&txt, 120))
                }
                "create_memory" => format!(
                    "Saving memory: {}",
                    args.get("name")
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string())
                ),
                "update_memory" => format!(
                    "Updating memory: {}",
                    args.get("memory_id")
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string())
                ),
                "delete_memory" => format!(
                    "Deleting memory: {}",
                    args.get("memory_id")
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string())
                ),
                "merge_memories" => {
                    let n = args
                        .get("memory_ids")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    let name = args
                        .get("name")
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string());
                    format!("Merging {n} memories → {name}")
                }
                "search_memories" => {
                    let query = args.get("query").map(value_to_py_str).unwrap_or_default();
                    if is_truthy(args.get("memory_id")) {
                        let mid = value_to_py_str(args.get("memory_id").unwrap());
                        format!("Looking up memory: {}", take_chars(&mid, 80))
                    } else if args.get("mode").and_then(Value::as_str) == Some("owner") {
                        format!("Searching owner memory: {}", take_chars(&query, 80))
                    } else if !query.is_empty() {
                        format!("Searching memories: {}", take_chars(&query, 80))
                    } else {
                        "Searching memories".to_string()
                    }
                }
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "skills" => {
            let skill = args
                .get("skill_id")
                .filter(|v| is_truthy(Some(*v)))
                .or_else(|| args.get("skill").filter(|v| is_truthy(Some(*v))))
                .map(value_to_py_str)
                .unwrap_or_else(|| "?".to_string());
            let display = match fn_name {
                "search_skills" => {
                    let q = args
                        .get("query")
                        .filter(|v| is_truthy(Some(*v)))
                        .map(value_to_py_str)
                        .unwrap_or_default();
                    format!("Searched skills: {}", take_chars(&q, 80))
                }
                "load_skill" => format!("Loaded skill: {skill}"),
                "read_skill_resource" => {
                    let raw_res = args
                        .get("resource")
                        .filter(|v| is_truthy(Some(*v)))
                        .map(value_to_py_str)
                        .unwrap_or_default();
                    let mut resource = take_chars(&raw_res, 100);
                    let prefix = format!("skill://{skill}/");
                    if let Some(stripped) = resource.strip_prefix(&prefix) {
                        resource = stripped.to_string();
                    }
                    if resource.is_empty() {
                        format!("Read skill: {skill}")
                    } else {
                        format!("Read {skill}: {resource}")
                    }
                }
                "request_skill_install" => {
                    let cid = args
                        .get("catalog_id")
                        .filter(|v| is_truthy(Some(*v)))
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_string());
                    format!("Installed skill: {cid}")
                }
                _ => format!("Previously activated skill: {skill}"),
            };
            (display, json!({"toolName": fn_name}))
        }
        "conv_ref" => {
            if fn_name == "list_conversations" {
                let kw = get_trimmed("keyword");
                let display = if kw.is_empty() {
                    "List conversations".to_string()
                } else {
                    format!("List conversations matching \"{kw}\"")
                };
                return (display, json!({"toolName": fn_name}));
            }
            let title = get_trimmed("_conv_title");
            let display = if !title.is_empty() {
                format!("Read conversation \"{title}\"")
            } else {
                let cid = get_trimmed("conversation_id");
                if cid.is_empty() {
                    "Read conversation".to_string()
                } else {
                    format!("Read conversation {}", take_chars(&cid, 8))
                }
            };
            (display, json!({"toolName": fn_name}))
        }
        "brain" => {
            let display = match fn_name {
                "project_board_read" => "Read the project board".to_string(),
                "project_charter_read" => "Read the project charter".to_string(),
                "project_charter_propose" => {
                    let title = get_trimmed("title");
                    if title.is_empty() {
                        "Propose a charter amendment".to_string()
                    } else {
                        format!("Propose to charter: {title}")
                    }
                }
                "project_peer_status" => {
                    let title = get_trimmed("_conv_title");
                    let cid = get_trimmed("conv_id");
                    if !title.is_empty() {
                        format!("Peer status: \"{title}\"")
                    } else if !cid.is_empty() {
                        format!("Peer status: conv {}", take_chars(&cid, 8))
                    } else {
                        "Live peer status".to_string()
                    }
                }
                "project_feed_read" => "Read the project activity feed".to_string(),
                "project_message" => {
                    let title = get_trimmed("_conv_title");
                    let to = get_trimmed("to_conv_id");
                    if !title.is_empty() {
                        format!("Message → \"{title}\"")
                    } else if !to.is_empty() {
                        format!("Message → conv {}", take_chars(&to, 8))
                    } else {
                        "Send a peer message".to_string()
                    }
                }
                "project_intervene" => {
                    let title = get_trimmed("_conv_title");
                    let to = get_trimmed("to_conv_id");
                    let kind = if is_truthy(args.get("hard_abort")) {
                        "Hard intervene"
                    } else {
                        "Advisory intervene"
                    };
                    if !title.is_empty() {
                        format!("{kind} → \"{title}\"")
                    } else if !to.is_empty() {
                        format!("{kind} → conv {}", take_chars(&to, 8))
                    } else {
                        kind.to_string()
                    }
                }
                "integration_status" => "Check Git integration status".to_string(),
                "integration_checkpoint" => {
                    let s = get_trimmed("summary");
                    if s.is_empty() {
                        "Checkpoint Git integration".to_string()
                    } else {
                        format!("Checkpoint Git integration: {s}")
                    }
                }
                "integration_submit" => {
                    let s = get_trimmed("summary");
                    if s.is_empty() {
                        "Submit Git integration".to_string()
                    } else {
                        format!("Submit Git integration: {s}")
                    }
                }
                other if other.starts_with("project_board_") => {
                    let verb = &other["project_board_".len()..];
                    let tid = get_trimmed("task_id");
                    if tid.is_empty() {
                        format!("Board {verb}")
                    } else {
                        format!("Board {verb}: {tid}")
                    }
                }
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "artifact" => {
            let display = if fn_name == "search_tool_artifact" {
                if let Some(arr) = args.get("searches").and_then(Value::as_array) {
                    if !arr.is_empty() {
                        format!("Search {} saved tool results", arr.len())
                    } else {
                        let q = get_trimmed("query");
                        if q.is_empty() {
                            "Search saved tool result".to_string()
                        } else {
                            format!("Search saved tool result: {q}")
                        }
                    }
                } else {
                    let q = get_trimmed("query");
                    if q.is_empty() {
                        "Search saved tool result".to_string()
                    } else {
                        format!("Search saved tool result: {q}")
                    }
                }
            } else if let Some(arr) = args.get("reads").and_then(Value::as_array) {
                if !arr.is_empty() {
                    format!("Read {} saved tool results", arr.len())
                } else {
                    "Read saved tool result".to_string()
                }
            } else {
                "Read saved tool result".to_string()
            };
            (display, json!({"toolName": fn_name}))
        }
        "todo" => {
            let Some(todos) = args.get("todos").and_then(Value::as_array) else {
                return (
                    "Updating checklist".to_string(),
                    json!({"toolName": fn_name}),
                );
            };
            if todos.is_empty() {
                return (
                    "Updating checklist".to_string(),
                    json!({"toolName": fn_name}),
                );
            }
            let total = todos.len();
            let done = todos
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
            (display, json!({"toolName": fn_name}))
        }
        "local_serve" => {
            let path = get_trimmed("model_path");
            let base = if path.is_empty() {
                String::new()
            } else {
                path.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_string()
            };
            let display = match fn_name {
                "local_serve_prepare" => {
                    if base.is_empty() {
                        "Inspect local model".to_string()
                    } else {
                        format!("Inspect local model: {base}")
                    }
                }
                "local_serve_deploy" => {
                    let engine = get_trimmed("engine");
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
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "scheduler" => {
            let display = match fn_name {
                "schedule_create" => {
                    let name = get_trimmed("name");
                    let sched = get_trimmed("schedule");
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
                    let action = get_trimmed("action");
                    if action.is_empty() {
                        "Manage schedule".to_string()
                    } else {
                        format!("Schedule: {action}")
                    }
                }
                "await_task" => {
                    let action = get_trimmed("action");
                    if action.is_empty() {
                        "Await task".to_string()
                    } else {
                        format!("Await task: {action}")
                    }
                }
                "poll" => {
                    let handles = handle_ids(fn_args);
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
                "kill" => {
                    let handle = get_trimmed("id");
                    if handle.is_empty() {
                        "Kill background handle".to_string()
                    } else {
                        format!("Kill: {}", handle_label(args, &handle))
                    }
                }
                "timer_create" => {
                    let instr = get_trimmed("check_instruction");
                    let clip = truncate_ellipsis(&instr, 60);
                    if clip.is_empty() {
                        "Create timer watcher".to_string()
                    } else {
                        format!("Create timer watcher: {clip}")
                    }
                }
                "timer_manage" => {
                    let action = get_trimmed("action");
                    if action.is_empty() {
                        "Manage timer watcher".to_string()
                    } else {
                        format!("Timer watcher: {action}")
                    }
                }
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "desktop" => {
            let path = get_trimmed("path");
            let display = match fn_name {
                "desktop_list_files" => {
                    if path.is_empty() {
                        "List local files".to_string()
                    } else {
                        format!("List local files: {path}")
                    }
                }
                "desktop_read_file" => {
                    if path.is_empty() {
                        "Read local file".to_string()
                    } else {
                        format!("Read local file: {path}")
                    }
                }
                "desktop_write_file" => {
                    if path.is_empty() {
                        "Write local file".to_string()
                    } else {
                        format!("Write local file: {path}")
                    }
                }
                "desktop_open_file" => {
                    if path.is_empty() {
                        "Open file on desktop".to_string()
                    } else {
                        format!("Open on desktop: {path}")
                    }
                }
                "desktop_open_app" => {
                    let app = get_trimmed("app");
                    if app.is_empty() {
                        "Open desktop app".to_string()
                    } else {
                        format!("Open app: {app}")
                    }
                }
                "desktop_run_command" => {
                    let cmd = get_trimmed("command");
                    if cmd.is_empty() {
                        "Run desktop command".to_string()
                    } else {
                        format!("Run on desktop: {cmd}")
                    }
                }
                "desktop_screenshot" => "Screenshot the desktop".to_string(),
                "desktop_gui_action" => {
                    let action = get_trimmed("action");
                    let text = get_trimmed("text");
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
                    let action = get_trimmed("action");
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
                    let device = get_trimmed("device");
                    let reason = get_trimmed("reason");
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
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "swarm" => {
            if fn_name == "spawn_agents" {
                let n = args
                    .get("agents")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if n == 0 {
                    return (
                        "Spawning agents…".to_string(),
                        json!({"toolName": "spawn_agents"}),
                    );
                }
                let plural = if n != 1 { "s" } else { "" };
                return (
                    format!("Spawning {n} agent{plural}…"),
                    json!({"toolName": "spawn_agents", "_swarm": true}),
                );
            }
            if fn_name == "await_agents" {
                let ids = args.get("ids").and_then(Value::as_array);
                let mode = args
                    .get("mode")
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "any".to_string());
                let label = match ids {
                    Some(arr) if !arr.is_empty() => {
                        let plural = if arr.len() != 1 { "s" } else { "" };
                        format!("Awaiting {} agent{plural} ({mode})", arr.len())
                    }
                    _ => format!("Awaiting all running agents ({mode})"),
                };
                return (label, json!({"toolName": "await_agents"}));
            }
            if fn_name == "get_agent_result" {
                if let Some(arr) = args.get("agent_ids").and_then(Value::as_array) {
                    if arr.len() > 1 {
                        return (
                            format!("Fetching {} agent results", arr.len()),
                            json!({"toolName": "get_agent_result"}),
                        );
                    }
                    if arr.len() == 1 {
                        let single = if arr[0].is_null() {
                            String::new()
                        } else {
                            value_to_py_str(&arr[0])
                        };
                        let label = if single.is_empty() {
                            "Fetching agent result".to_string()
                        } else {
                            format!("Fetching result for {single}")
                        };
                        return (label, json!({"toolName": "get_agent_result"}));
                    }
                }
                let single = args
                    .get("agent_id")
                    .filter(|v| is_truthy(Some(*v)))
                    .map(value_to_py_str)
                    .unwrap_or_default();
                let label = if single.is_empty() {
                    "Fetching agent result".to_string()
                } else {
                    format!("Fetching result for {single}")
                };
                return (label, json!({"toolName": "get_agent_result"}));
            }
            let title_case = fn_name
                .replace('_', " ")
                .split_whitespace()
                .map(|w| {
                    let mut c = w.chars();
                    match c.next() {
                        None => String::new(),
                        Some(f) => {
                            f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase()
                        }
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            (title_case, json!({"toolName": fn_name}))
        }
        "compact" => (
            "Compacting context…".to_string(),
            json!({"toolName": fn_name}),
        ),
        "image_gen" => {
            let raw = args
                .get("prompt")
                .filter(|v| is_truthy(Some(*v)))
                .map(value_to_py_str)
                .unwrap_or_else(|| "…".to_string());
            let prompt = truncate_ellipsis(&raw, 2000);
            (
                format!("Generating: {prompt}"),
                json!({"toolName": "generate_image", "imagePrompt": prompt}),
            )
        }
        "inspect_image" => {
            let path = args
                .get("path")
                .filter(|v| is_truthy(Some(*v)))
                .map(value_to_py_str)
                .unwrap_or_else(|| "?".to_string());
            let canon = canonical_image_ref(&path);
            let base = if !canon.is_empty() {
                let b = canon.rsplit('/').next().unwrap_or("");
                if b.is_empty() {
                    canon
                } else {
                    b.to_string()
                }
            } else {
                let b = path.rsplit('/').next().unwrap_or("");
                if b.is_empty() {
                    path
                } else {
                    b.to_string()
                }
            };
            let mut ops = Vec::new();
            let has_crop = args.get("crop").is_some_and(|v| !v.is_null());
            if has_crop {
                ops.push("crop".to_string());
            }
            if !has_crop && is_truthy(args.get("zoom")) {
                let z = args.get("zoom").unwrap();
                let zf = match z {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                };
                match zf {
                    Some(v) => ops.push(format!("{}×", format_py_g(v))),
                    None => ops.push("zoom".to_string()),
                }
            }
            if is_truthy(args.get("rotate")) {
                ops.push(format!("{}°", value_to_py_str(args.get("rotate").unwrap())));
            }
            if is_truthy(args.get("grid")) {
                ops.push("grid".to_string());
            }
            let suffix = if ops.is_empty() {
                String::new()
            } else {
                format!(" — {}", ops.join(", "))
            };
            (
                format!("{base}{suffix}"),
                json!({"toolName": "inspect_image"}),
            )
        }
        "inspect_video" => {
            let path = args
                .get("path")
                .filter(|v| is_truthy(Some(*v)))
                .map(value_to_py_str)
                .unwrap_or_else(|| "?".to_string());
            let base = mv_base(&path);
            let shown_base = if base.is_empty() { path } else { base };
            let start = args.get("start").filter(|v| !v.is_null());
            let end = args.get("end").filter(|v| !v.is_null());
            let suffix = if start.is_some() || end.is_some() {
                let s = start
                    .map(clock_hms)
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "00:00".to_string());
                let e = end
                    .map(clock_hms)
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| "end".to_string());
                format!(" — {s}–{e}")
            } else {
                String::new()
            };
            (
                format!("{shown_base}{suffix}"),
                json!({"toolName": "inspect_video"}),
            )
        }
        "motion_video" => {
            let display = match fn_name {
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
                    let scenes = mv_base(
                        &args
                            .get("scenes_path")
                            .map(value_to_py_str)
                            .unwrap_or_default(),
                    );
                    let srt = mv_base(
                        &args
                            .get("srt_path")
                            .map(value_to_py_str)
                            .unwrap_or_default(),
                    );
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
                    let scene = mv_base(
                        &args
                            .get("project_dir")
                            .map(value_to_py_str)
                            .unwrap_or_default(),
                    );
                    if scene.is_empty() {
                        "Run static gates".to_string()
                    } else {
                        format!("Static gates: {scene}")
                    }
                }
                "motion_video_render" => {
                    let scene = mv_base(
                        &args
                            .get("project_dir")
                            .map(value_to_py_str)
                            .unwrap_or_default(),
                    );
                    let out = mv_base(&args.get("output").map(value_to_py_str).unwrap_or_default());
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
                    if !out.is_empty() {
                        d.push_str(&format!(" → {out}"));
                    }
                    d.push_str(&format!(" ({quality})"));
                    d
                }
                "motion_video_probe" => {
                    let target =
                        mv_base(&args.get("path").map(value_to_py_str).unwrap_or_default());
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
                    let out = mv_base(&args.get("output").map(value_to_py_str).unwrap_or_default());
                    let mut d = format!("Concat {n} scene{}", if n != 1 { "s" } else { "" });
                    if !out.is_empty() {
                        d.push_str(&format!(" → {out}"));
                    }
                    d
                }
                "motion_video_narrate" => {
                    let out =
                        mv_base(&args.get("out_dir").map(value_to_py_str).unwrap_or_default());
                    let alignment = args
                        .get("alignment")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("loose")
                        .trim();
                    let mut d = "Narrate scenes".to_string();
                    if !out.is_empty() {
                        d.push_str(&format!(" → {out}/"));
                    }
                    if alignment != "loose" {
                        d.push_str(&format!(" ({alignment})"));
                    }
                    d
                }
                "motion_video_mux" => {
                    let out = mv_base(&args.get("output").map(value_to_py_str).unwrap_or_default());
                    if out.is_empty() {
                        "Mux narration + video".to_string()
                    } else {
                        format!("Mux narration → {out}")
                    }
                }
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "produce" => {
            let display = match fn_name {
                "produce_video" => {
                    let topic = get_trimmed("topic");
                    if topic.is_empty() {
                        "Produce video".to_string()
                    } else {
                        format!("Produce video: {}", take_chars(&topic, 80))
                    }
                }
                "produce_report" => {
                    let topic = get_trimmed("topic");
                    let depth = args
                        .get("depth")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("standard")
                        .trim();
                    let mut d = if topic.is_empty() {
                        "Research report".to_string()
                    } else {
                        format!("Research report: {}", take_chars(&topic, 80))
                    };
                    if depth != "standard" {
                        d.push_str(&format!(" ({depth})"));
                    }
                    d
                }
                "produce_slides" => {
                    let topic = get_trimmed("topic");
                    let style = get_trimmed("style");
                    let mut d = if topic.is_empty() {
                        "Produce slides".to_string()
                    } else {
                        format!("Produce slides: {}", take_chars(&topic, 80))
                    };
                    if !style.is_empty() {
                        d.push_str(&format!(" ({})", take_chars(&style, 30)));
                    }
                    d
                }
                "edit_slides" => {
                    let page = args.get("page").filter(|v| is_truthy(Some(*v)));
                    let instr = get_trimmed("instruction");
                    let mut d = match page {
                        Some(p) => format!("Edit slide {}", value_to_py_str(p)),
                        None => "Edit a slide".to_string(),
                    };
                    if !instr.is_empty() {
                        d.push_str(&format!(": {}", take_chars(&instr, 60)));
                    }
                    d
                }
                "edit_video" => {
                    let scene = args.get("scene").filter(|v| is_truthy(Some(*v)));
                    let instr = get_trimmed("instruction");
                    let mut d = match scene {
                        Some(s) => format!("Edit video scene {}", value_to_py_str(s)),
                        None => "Edit video".to_string(),
                    };
                    if !instr.is_empty() {
                        d.push_str(&format!(": {}", take_chars(&instr, 60)));
                    }
                    d
                }
                "patch_slides" => match args.get("page").filter(|v| is_truthy(Some(*v))) {
                    Some(p) => format!("Patch slide {}", value_to_py_str(p)),
                    None => "Patch slides".to_string(),
                },
                "restyle_slides" => {
                    let theme = get_trimmed("theme");
                    if theme.is_empty() {
                        "Restyle deck".to_string()
                    } else {
                        format!("Restyle deck: {}", take_chars(&theme, 40))
                    }
                }
                "revert_slides" => "Revert deck to a previous version".to_string(),
                "revert_video" => "Revert video scene edit".to_string(),
                "produce_research" => {
                    let dir = get_trimmed("direction");
                    if dir.is_empty() {
                        "Research ideas".to_string()
                    } else {
                        format!("Research ideas: {}", take_chars(&dir, 80))
                    }
                }
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "paper_build" => {
            let display = match fn_name {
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
                    let path = get_trimmed("path");
                    if !path.is_empty() {
                        d.push_str(&format!(": {}", take_chars(&path, 60)));
                    }
                    d
                }
                "paper_layout" => "Paper page budget".to_string(),
                "paper_cite_search" => {
                    let q = get_trimmed("query");
                    if q.is_empty() {
                        "Citation search".to_string()
                    } else {
                        format!("Citation search: {}", take_chars(&q, 60))
                    }
                }
                "paper_cite_insert" => {
                    let r = {
                        let a = get_trimmed("anchor");
                        if a.is_empty() {
                            get_trimmed("reference")
                        } else {
                            a
                        }
                    };
                    if r.is_empty() {
                        "Insert citation".to_string()
                    } else {
                        format!("Insert citation: {}", take_chars(&r, 50))
                    }
                }
                "paper_citation_audit" => "Audit paper citations".to_string(),
                "paper_check" => "Run paper quality checks".to_string(),
                "paper_review" => "Review paper".to_string(),
                "paper_scaffold" => "Scaffold paper structure".to_string(),
                "paper_propose_edits" => "Propose paper edits".to_string(),
                "paper_import_arxiv" => {
                    let r = {
                        let a = get_trimmed("arxiv_id");
                        if a.is_empty() {
                            get_trimmed("url")
                        } else {
                            a
                        }
                    };
                    if r.is_empty() {
                        "Import arXiv paper".to_string()
                    } else {
                        format!("Import arXiv: {}", take_chars(&r, 60))
                    }
                }
                _ => fn_name.to_string(),
            };
            (display, json!({"toolName": fn_name}))
        }
        "search_settings" => {
            let mut keys: Vec<String> = args
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, _)| k.clone())
                .collect();
            keys.sort();
            if keys.is_empty() {
                return (
                    "Read fetch blocklist".to_string(),
                    json!({"toolName": fn_name}),
                );
            }
            let mut shown = keys.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
            if keys.len() > 4 {
                shown.push_str(&format!(" +{} more", keys.len() - 4));
            }
            (
                format!("Edit fetch blocklist: {shown}"),
                json!({"toolName": fn_name}),
            )
        }
        "human_guidance" => {
            let raw = args
                .get("question")
                .filter(|v| is_truthy(Some(*v)))
                .map(value_to_py_str)
                .unwrap_or_else(|| "…".to_string());
            let q = truncate_ellipsis(&raw, 2000);
            (q, json!({"toolName": "ask_human"}))
        }
        "workflow" => {
            let label = workflow_tool_label(fn_name).unwrap_or(fn_name);
            (label.to_string(), json!({"toolName": fn_name}))
        }
        _ => (fn_name.to_string(), json!({"toolName": fn_name})),
    }
}

pub fn format_persisted_read_labels(items: &[Value]) -> String {
    let mut labels: Vec<String> = Vec::new();
    let mut persisted_count = 0usize;
    for item in items {
        let Some(io) = item.as_object() else {
            continue;
        };
        if let Some(friendly) = io
            .get("friendly")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            persisted_count += 1;
            labels.push(friendly.to_string());
            continue;
        }
        let p = io.get("path").and_then(Value::as_str).unwrap_or("");
        let base = p.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(p);
        let sl = io.get("start_line").filter(|v| !v.is_null());
        let el = io.get("end_line").filter(|v| !v.is_null());
        match (sl, el) {
            (Some(s), Some(e)) => labels.push(format!(
                "{base} L{}-{}",
                value_to_py_str(s),
                value_to_py_str(e)
            )),
            (Some(s), None) => labels.push(format!("{base} L{}+", value_to_py_str(s))),
            _ => labels.push(base.to_string()),
        }
    }
    if persisted_count == 0 {
        return String::new();
    }
    let n = labels.len();
    let plural = if n != 1 { "s" } else { "" };
    let header = if persisted_count == n {
        format!("Read {n} saved result{plural}")
    } else {
        format!("Read {n} file{plural}")
    };
    let body = labels
        .iter()
        .map(|l| format!("• {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{header}:\n{body}")
}

pub fn tool_attention_kind(permission: &str, is_artifact_tool: bool) -> &'static str {
    if permission == "approval" {
        "interactive"
    } else if permission == "read" || is_artifact_tool {
        "routine"
    } else {
        "important"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rootname_prefix_and_short_url() {
        assert_eq!(
            split_rootname_prefix("app:src/main.rs"),
            ("app".to_string(), "src/main.rs".to_string())
        );
        assert_eq!(
            split_rootname_prefix("/abs/path"),
            (String::new(), "/abs/path".to_string())
        );
        assert_eq!(
            split_rootname_prefix("C:\\Windows"),
            (String::new(), "C:\\Windows".to_string())
        );
        assert_eq!(
            short_url("https://github.com/org/repo/", 60),
            "github.com/org/repo"
        );
    }

    #[test]
    fn test_mcp_arg_suffix_and_modifiers() {
        let args = json!({
            "file_path": "main.tex",
            "section_title": "Introduction",
            "project_id": "69f21000000000000000cca7",
            "regex": "foo.*bar",
            "dry_run": true
        });
        let s = mcp_arg_suffix(&args, None, None);
        assert_eq!(
            s,
            "main.tex › Introduction · /foo.*bar/ · dry-run @ 69f21…cca7"
        );
    }

    #[test]
    fn test_render_tool_display_web_search_and_swarm() {
        let (disp, extra) = render_tool_display(
            "web_search",
            "web_search",
            &json!({"queries": [{"query": "rust"}, {"query": "python"}]}),
        );
        assert_eq!(disp, "2 searches:\n• rust\n• python");
        assert_eq!(extra["toolName"], "web_search");
        let (s_disp, s_extra) = render_tool_display(
            "swarm",
            "spawn_agents",
            &json!({"agents": [{"role": "a"}, {"role": "b"}]}),
        );
        assert_eq!(s_disp, "Spawning 2 agents…");
        assert_eq!(s_extra["_swarm"], true);
    }
}
