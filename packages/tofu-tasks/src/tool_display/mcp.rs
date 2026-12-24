//! Pure-Rust MCP tool display formatting (zero `regex` / `url` dependencies).

use serde_json::{Map, Value};

use crate::util::{is_truthy, value_to_py_str};

use super::{short_url, truncate_ellipsis};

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

/// Split a namespaced MCP tool name (`mcp__<server>__<tool>`) into `(server, tool)`.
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

fn doc_cid(val: &Value) -> String {
    if val.is_null() {
        return String::new();
    }
    let raw = value_to_py_str(val);
    let s = raw.trim();
    for marker in ["/collabpage/", "/page/"] {
        if let Some(pos) = s.find(marker) {
            let after = &s[pos + marker.len()..];
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return digits;
            }
        }
    }
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        s.to_string()
    } else {
        String::new()
    }
}

fn short_project_id(pid: &str) -> String {
    let s = pid.trim();
    if s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return format!("{}…{}", &s[..5], &s[s.len() - 4..]);
    }
    s.to_string()
}

fn short_doc_id(val: &Value) -> String {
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
        return cid;
    }
    s.to_string()
}

fn short_job_id(val: &str) -> String {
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

fn render_mcp_arg(key: &str, val: &Value) -> String {
    if val.is_null() {
        return String::new();
    }
    let raw = value_to_py_str(val);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut s = match key {
        "project_id" => short_project_id(trimmed),
        "doc" => short_doc_id(val),
        "url" => short_url(trimmed, MCP_SEG_MAX),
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

fn render_modifier_chip(key: &str, val: &Value) -> String {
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

fn mcp_modifier_chips(ao: &Map<String, Value>, resource: &str) -> Vec<String> {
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

pub(crate) fn mcp_arg_suffix(ao: &Map<String, Value>) -> String {
    let mut container = String::new();
    if is_truthy(ao.get("owner")) && is_truthy(ao.get("repo")) {
        let owner = ao
            .get("owner")
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        let repo = ao
            .get("repo")
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        container = truncate_ellipsis(&format!("{owner}/{repo}"), MCP_SEG_MAX);
    } else if let (Some(cluster_val), Some(ns_val)) = (
        ao.get("cluster").filter(|v| is_truthy(Some(*v))),
        ao.get("namespace").filter(|v| is_truthy(Some(*v))),
    ) {
        let cluster = value_to_py_str(cluster_val);
        let ns = value_to_py_str(ns_val);
        container = truncate_ellipsis(&format!("{cluster}/{ns}"), MCP_SEG_MAX);
    } else {
        for key in MCP_CONTAINER_KEYS {
            if let Some(v) = ao.get(*key) {
                let rendered = render_mcp_arg(key, v);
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
            let rendered = render_mcp_arg(key, v);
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

    let chips = mcp_modifier_chips(ao, &resource);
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

fn mcp_batch_paths(ao: &Map<String, Value>) -> Vec<(String, bool)> {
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

/// Format a namespaced `mcp__<server>__<tool>` or generic `mcp_call` start label.
pub(crate) fn format_mcp_start(tool_name: &str, args: &Map<String, Value>) -> String {
    let (head, effective_args) = if let Some((server, tool)) = parse_namespaced_mcp_name(tool_name)
    {
        (format!("{server}/{tool}"), args.clone())
    } else if tool_name == "mcp_call" {
        let server = args
            .get("server")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let tool = args
            .get("tool")
            .or_else(|| args.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let head = match (server.is_empty(), tool.is_empty()) {
            (false, false) => format!("{server}/{tool}"),
            (true, false) => format!("MCP {tool}"),
            (false, true) => format!("MCP {server}"),
            (true, true) => "MCP call".to_string(),
        };
        let inner = args
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| args.clone());
        (head, inner)
    } else {
        (tool_name.to_string(), args.clone())
    };

    let batch_paths = mcp_batch_paths(&effective_args);
    if !batch_paths.is_empty() {
        let n = batch_paths.len();
        let lines = batch_paths
            .iter()
            .map(|(p, is_del)| format!("• {}{p}", if *is_del { "− " } else { "" }))
            .collect::<Vec<_>>()
            .join("\n");
        let container = if let (Some(owner), Some(repo)) = (
            effective_args.get("owner").filter(|v| is_truthy(Some(*v))),
            effective_args.get("repo").filter(|v| is_truthy(Some(*v))),
        ) {
            format!("{}/{}", value_to_py_str(owner), value_to_py_str(repo))
        } else {
            String::new()
        };
        let scope = if container.is_empty() {
            String::new()
        } else {
            format!(" @ {container}")
        };
        let plural = if n != 1 { "s" } else { "" };
        return format!("{head} — {n} file{plural}{scope}:\n{lines}");
    }

    let suffix = mcp_arg_suffix(&effective_args);
    if suffix.is_empty() {
        head
    } else {
        format!("{head} — {suffix}")
    }
}
