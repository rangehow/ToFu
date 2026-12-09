//! Canonical pure-Rust tool display & result-card formatting for every ToFu tool family.
//!
//! Zero external runtime dependencies beyond `serde_json` (`#![forbid(unsafe_code)]`).
//! Shared by the execution engine (`tofu-core-rs`), front host (`tofu-front-rs`),
//! and replay/projection layers so live tool cards and persisted transcripts always
//! render identical, human-readable labels and structured result metadata.

mod browser;
mod mcp;
mod result;
mod start;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::util::{is_truthy, truncate_chars, value_to_py_str};

pub use mcp::parse_namespaced_mcp_name;
pub use result::format_tool_result;
pub use start::format_tool_start;

/// Formatted start-of-execution presentation for a tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolStartDisplay {
    pub query: String,
    pub attention_kind: &'static str,
    pub extra_fields: Map<String, Value>,
}

/// Formatted end-of-execution result-card presentation for a settled tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultDisplay {
    pub query_override: Option<String>,
    pub results: Option<Vec<Value>>,
    pub extra_fields: Map<String, Value>,
}

/// Classify a tool's user-attention level (`"interactive"`, `"routine"`, or `"important"`).
///
/// Unknown tools fail closed to `"important"` so uncatalogued mutating or external
/// actions are never silently downgraded to routine noise.
pub fn tool_attention_kind(tool_name: &str) -> &'static str {
    match tool_name {
        // Interactive / human-in-the-loop approval or decision gates
        "ask_human"
        | "ask_user_question"
        | "request_approval"
        | "request_user_decision"
        | "channel_outbox_approve" => "interactive",

        // Routine read-only, search, inspection, listing, polling, and status tools
        "read_file"
        | "read_files"
        | "list_dir"
        | "list_files"
        | "glob"
        | "find_files"
        | "grep_search"
        | "search_files"
        | "repo_map"
        | "code_symbols"
        | "search_tools"
        | "git_status"
        | "git_diff"
        | "git_log"
        | "web_search"
        | "web_fetch"
        | "fetch_url"
        | "search_memories"
        | "recall_memory"
        | "read_working_facts"
        | "search_knowledge"
        | "knowledge_search"
        | "knowledge_get"
        | "knowledge_list"
        | "read_artifact"
        | "list_artifacts"
        | "read_tool_artifact"
        | "search_tool_artifact"
        | "recall_span"
        | "poll"
        | "check_background_command"
        | "schedule_list"
        | "todo_list"
        | "list_agents"
        | "subagent_status"
        | "get_agent_result"
        | "await_agents"
        | "swarm_status"
        | "list_conversations"
        | "get_conversation"
        | "get_conversation_status"
        | "project_info"
        | "project_list"
        | "worktree_list"
        | "project_board_read"
        | "project_charter_read"
        | "project_peer_status"
        | "project_feed_read"
        | "get_project_workers"
        | "get_project_assignment"
        | "get_project_messages"
        | "list_project_leads"
        | "get_router_projects"
        | "router_portfolio"
        | "router_instruction_list"
        | "router_inspect"
        | "channel_threads"
        | "channel_read"
        | "channel_outbox"
        | "channels_list"
        | "watchdog_snapshot"
        | "integration_status"
        | "topology_board"
        | "pd_dag_board_snapshot"
        | "orchestration_status"
        | "resource_query"
        | "search_skills"
        | "load_skill"
        | "read_skill_resource"
        | "skills_list"
        | "skills_read"
        | "inspect_image"
        | "inspect_video"
        | "inspect_tool_effect"
        | "compact_context"
        | "browser_list_tabs"
        | "browser_tabs"
        | "browser_read_page"
        | "browser_research_page"
        | "browser_snapshot"
        | "browser_get_text"
        | "browser_screenshot"
        | "browser_get_cookies"
        | "browser_get_history"
        | "browser_devtools"
        | "browser_site"
        | "browser_preview_page"
        | "browser_wait"
        | "browser_som_overlay"
        | "desktop_list_files"
        | "desktop_read_file"
        | "desktop_screenshot"
        | "desktop_system_info"
        | "desktop_status"
        | "node_status"
        | "local_serve_status"
        | "local_serve_list"
        | "local_serve_prepare"
        | "paper_search"
        | "paper_read"
        | "paper_cite"
        | "paper_cite_search"
        | "paper_citation_audit"
        | "paper_layout"
        | "paper_check"
        | "paper_review"
        | "research_search"
        | "research_status"
        | "motion_video_env_check"
        | "motion_video_storyboard_check"
        | "motion_video_check"
        | "motion_video_probe"
        | "cinema_analyze_reference"
        | "cinema_check_clip"
        | "cinema_audio_analyze"
        | "cinema_cost_quote"
        | "cinema_taste_summary" => "routine",

        // Mutating, execution, gateway, swarm-launch, MCP, and unknown tools
        _ => "important",
    }
}

/// Mint a unique synthetic program call ID matching the frontend's
/// `program-activity.ts` local-alias contract (`/__tofu_local_[1-9]\d*$/`).
///
/// Reuses the trimmed `provider_call_id` (capped to 80 chars, or `"program"` when
/// empty) if not yet in `used_ids`; otherwise appends `__tofu_local_{n}` for the
/// lowest positive `n >= 1` not present in `used_ids`, and records the minted ID
/// into `used_ids`.
pub fn mint_program_call_id(provider_call_id: &str, used_ids: &mut HashSet<String>) -> String {
    let trimmed = provider_call_id.trim();
    let base = if trimmed.is_empty() {
        "program".to_string()
    } else {
        truncate_chars(trimmed, 80)
    };
    if !used_ids.contains(&base) {
        used_ids.insert(base.clone());
        return base;
    }
    let mut ordinal: usize = 1;
    loop {
        let candidate = format!("{base}__tofu_local_{ordinal}");
        if !used_ids.contains(&candidate) {
            used_ids.insert(candidate.clone());
            return candidate;
        }
        ordinal += 1;
    }
}

// ── Shared pure formatting utilities ─────────────────────────────────────────

pub(crate) fn normalize_args_object(args: &Value) -> Map<String, Value> {
    match args {
        Value::Object(m) => m.clone(),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

pub(crate) fn get_trimmed(args: &Map<String, Value>, key: &str) -> String {
    args.get(key)
        .filter(|v| is_truthy(Some(*v)))
        .map(value_to_py_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(crate) fn first_nonempty(args: &Map<String, Value>, keys: &[&str]) -> String {
    for k in keys {
        let val = get_trimmed(args, k);
        if !val.is_empty() {
            return val;
        }
    }
    String::new()
}

pub(crate) fn truncate_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn one_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_ellipsis(&flat, max_chars)
}

pub(crate) fn path_basename(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

/// Pure-Rust `host + path` shortener matching pre-cutover `short_url` without the `url` crate.
pub(crate) fn short_url(url_str: &str, max_len: usize) -> String {
    let trimmed = url_str.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let after_scheme = if let Some(idx) = trimmed.find("://") {
        &trimmed[idx + 3..]
    } else if let Some(rest) = trimmed.strip_prefix("//") {
        rest
    } else {
        return truncate_chars(trimmed, max_len);
    };
    let no_frag = after_scheme.split('#').next().unwrap_or(after_scheme);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let (authority, raw_path) = match no_query.find('/') {
        Some(i) => (&no_query[..i], &no_query[i..]),
        None => (no_query, ""),
    };
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() {
        return truncate_chars(trimmed, max_len);
    }
    format_host_path(host, raw_path, max_len)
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

pub(crate) fn humanize_tool_name(tool_name: &str) -> String {
    let cleaned = tool_name.trim();
    if cleaned.is_empty() {
        return "Tool".to_string();
    }
    let words: Vec<String> = cleaned
        .split(['_', '-', '.'])
        .filter(|w| !w.is_empty())
        .enumerate()
        .map(|(idx, w)| {
            if idx == 0 {
                let mut chars = w.chars();
                match chars.next() {
                    None => String::new(),
                    Some(first) => {
                        first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                    }
                }
            } else {
                w.to_lowercase()
            }
        })
        .collect();
    if words.is_empty() {
        "Tool".to_string()
    } else {
        words.join(" ")
    }
}
