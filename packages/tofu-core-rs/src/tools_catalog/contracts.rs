//! Single-source tool contracts, JSON Schema validation, clamping, display-text
//! shortening, execution deadlines, and effect-recovery policy.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog`, `packages/tofu-core-rs/src/tools_catalog`, and
//! `packages/tofu-core-rs/src/tools_catalog`.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use unicode_general_category::{get_general_category, GeneralCategory};

use crate::tools_catalog::error::{ToolsError, ToolsResult};
use crate::tools_catalog::json_exact::dump_python_json;

pub const MAX_DECODED_RESULT_SCHEMA_BYTES: usize = 32768;
pub const TOOL_CONTRACT_VERSION: &str = "tofu.tool-contract/v2";
pub const TOOL_CONTRACT_DEFAULT_NEXT_ACTION: &str = "Match arguments_schema and retry.";
pub const DISPLAY_TEXT_ELLIPSIS: &str = "\u{2026}";
pub const TOOL_WAIT_COMPLETION_ALLOWANCE_MS: u64 = 60_000;

const WAIT_PARAMETERS: &[&str] = &["timeout_seconds", "wait_s", "timeout_sec"];
const PROVIDER_OMITTED_TOOL_FIELDS: &[&str] = &["decoded_result_schema"];

fn provider_safe_tool_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]+$").expect("valid regex"))
}

/// Exact Unicode East Asian Width `W` and `F` code point ranges matching Python's `unicodedata`.
const EAST_ASIAN_WIDE_OR_FULL: &[(u32, u32)] = &[
    (0x1100, 0x115F),
    (0x231A, 0x231B),
    (0x2329, 0x232A),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x2FFB),
    (0x3000, 0x303E),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x312F),
    (0x3131, 0x318E),
    (0x3190, 0x31E3),
    (0x31F0, 0x321E),
    (0x3220, 0x3247),
    (0x3250, 0x4DBF),
    (0x4E00, 0xA48C),
    (0xA490, 0xA4C6),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE52),
    (0xFE54, 0xFE66),
    (0xFE68, 0xFE6B),
    (0xFF01, 0xFF60),
    (0xFFE0, 0xFFE6),
    (0x16FE0, 0x16FE4),
    (0x16FF0, 0x16FF1),
    (0x17000, 0x187F7),
    (0x18800, 0x18CD5),
    (0x18D00, 0x18D08),
    (0x1AFF0, 0x1AFF3),
    (0x1AFF5, 0x1AFFB),
    (0x1AFFD, 0x1AFFE),
    (0x1B000, 0x1B122),
    (0x1B132, 0x1B132),
    (0x1B150, 0x1B152),
    (0x1B155, 0x1B155),
    (0x1B164, 0x1B167),
    (0x1B170, 0x1B2FB),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F200, 0x1F202),
    (0x1F210, 0x1F23B),
    (0x1F240, 0x1F248),
    (0x1F250, 0x1F251),
    (0x1F260, 0x1F265),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D7),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA88),
    (0x1FA90, 0x1FABD),
    (0x1FABF, 0x1FAC5),
    (0x1FACE, 0x1FADB),
    (0x1FAE0, 0x1FAE8),
    (0x1FAF0, 0x1FAF8),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

fn is_east_asian_wide_or_full(ch: char) -> bool {
    let cp = ch as u32;
    EAST_ASIAN_WIDE_OR_FULL
        .binary_search_by(|&(lo, hi)| {
            if cp < lo {
                std::cmp::Ordering::Greater
            } else if cp > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_mark(ch: char) -> bool {
    matches!(
        get_general_category(ch),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

fn joins_preceding(chars: &[char], index: usize) -> bool {
    let ch = chars[index];
    is_mark(ch)
        || ch == '\u{200d}'
        || chars[index - 1] == '\u{200d}'
        || ('\u{1f3fb}'..='\u{1f3ff}').contains(&ch)
}

fn is_word_char(ch: char) -> bool {
    (ch.is_alphanumeric() || is_mark(ch)) && !is_east_asian_wide_or_full(ch)
}

pub fn shorten_display_text(value: &str, limit: i64) -> String {
    if limit < 1 {
        return value.to_string();
    }
    let limit_usize = limit as usize;
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= limit_usize {
        return value.to_string();
    }
    let ellipsis_len = DISPLAY_TEXT_ELLIPSIS.chars().count();
    let mut cut = limit_usize.saturating_sub(ellipsis_len);
    while cut > 0 && joins_preceding(&chars, cut) {
        cut -= 1;
    }
    if cut > 0 && is_word_char(chars[cut - 1]) && is_word_char(chars[cut]) {
        let mut start = cut;
        while start > 0 && is_word_char(chars[start - 1]) {
            start -= 1;
        }
        if start > 0 {
            cut = start;
        }
    }
    let prefix: String = chars[..cut].iter().collect();
    format!("{}{}", prefix.trim_end(), DISPLAY_TEXT_ELLIPSIS)
}

pub fn display_text_warning(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    match (before, after) {
        (Some(b), Some(a)) => format!(
            "{path} had {} characters, more than this display field allows; it was shortened to {} characters ending in \"{DISPLAY_TEXT_ELLIPSIS}\" instead of rejecting the call.",
            b.chars().count(),
            a.chars().count()
        ),
        _ => format!(
            "{path} was longer than this display field allows; it was shortened, ending in \"{DISPLAY_TEXT_ELLIPSIS}\", instead of rejecting the call."
        ),
    }
}

pub fn display_text_warnings(
    original: &Value,
    repaired: &Value,
    repairs: &[(String, String)],
) -> Vec<String> {
    let mut notes = Vec::new();
    let orig_map = original.as_object();
    let rep_map = repaired.as_object();
    for (path, pattern) in repairs {
        if pattern != "truncate_max_length" {
            continue;
        }
        let key = path.strip_prefix("$.").unwrap_or("");
        let before = orig_map.and_then(|m| m.get(key)).and_then(Value::as_str);
        let after = rep_map.and_then(|m| m.get(key)).and_then(Value::as_str);
        notes.push(display_text_warning(path, before, after));
    }
    notes
}

pub fn retired_arguments(tool_name: &str) -> &'static [&'static str] {
    match tool_name {
        "execute" => &["execution"],
        "search_memories" => &["top_k"],
        "search_skills" => &["limit"],
        "read_tool_artifact" => &["limit"],
        "search_tool_artifact" => &["limit"],
        "edit_file" => &["atomic"],
        "timer_create" => &["poll_interval"],
        _ => &[],
    }
}

pub fn never_clamp_params(tool_name: &str) -> &'static [&'static str] {
    match tool_name {
        "get_conversation" => &["before"],
        "update_task_progress" => &["expected_revision"],
        "dispatch_project_assignment" => &["expected_revision"],
        "review_project_work" => &["result_revision", "acceptance_results"],
        "delegate_project_work" => &[
            "max_tokens",
            "max_model_requests",
            "max_tool_calls",
            "dependencies",
            "rework_of",
        ],
        _ => &[],
    }
}

pub fn display_text_params(tool_name: &str) -> &'static [&'static str] {
    match tool_name {
        "create_conversation" => &["title"],
        "delegate_project_work" => &["title"],
        "edit_file" => &["description"],
        "report_to_user" => &["title"],
        _ => &[],
    }
}

pub fn long_content_params(tool_name: &str) -> &'static [&'static str] {
    match tool_name {
        "report_to_user" => &["message"],
        "send_project_message" => &["content"],
        _ => &[],
    }
}

pub struct ArgumentAlternativesRule {
    pub names: &'static [&'static str],
    pub exactly_one: bool,
    pub next_action: &'static str,
}

pub fn argument_alternatives_rule(tool_name: &str) -> Option<ArgumentAlternativesRule> {
    match tool_name {
        "execute" => Some(ArgumentAlternativesRule {
            names: &["input", "calls"],
            exactly_one: true,
            next_action: "Provide either raw input or a JSON calls batch, never both.",
        }),
        "update_task_progress" => Some(ArgumentAlternativesRule {
            names: &["changes", "tasks", "read"],
            exactly_one: true,
            next_action: "Pass changes/remove_titles/prune_terminal/prune_limits/prune_statuses/prune_orphaned_dispatches for a patch, tasks with summary for replacement, or read={} to inspect without writing.",
        }),
        "browser_preview_page" => Some(ArgumentAlternativesRule {
            names: &["path", "url"],
            exactly_one: true,
            next_action: "Pass path for a project .html file, or url for an HTTP(S) page.",
        }),
        "timer_create" => Some(ArgumentAlternativesRule {
            names: &["check_instruction", "condition_command"],
            exactly_one: false,
            next_action: "Add check_instruction (model-judged readiness), condition_command (shell predicate), or both.",
        }),
        "browser_download_url_to_server" => Some(ArgumentAlternativesRule {
            names: &["url", "text", "selector"],
            exactly_one: false,
            next_action: "Pass the exact HTTP(S) file url, or text/selector naming a download link on the open page.",
        }),
        "read_files" => Some(ArgumentAlternativesRule {
            names: &["path", "reads"],
            exactly_one: false,
            next_action: "Pass path for one file, or reads with one {path, start_line?, end_line?} entry per file.",
        }),
        "search_files" => Some(ArgumentAlternativesRule {
            names: &["pattern", "searches"],
            exactly_one: false,
            next_action: "Pass pattern for one search, or searches with one {pattern, path?} entry per operation.",
        }),
        "find_files" => Some(ArgumentAlternativesRule {
            names: &["pattern", "searches"],
            exactly_one: false,
            next_action: "Pass pattern for one find, or searches with one {pattern, path?} entry per operation.",
        }),
        "channel_read" => Some(ArgumentAlternativesRule {
            names: &["thread", "event_id"],
            exactly_one: true,
            next_action: "Pass thread (for example dx:gid:123) for a page of its events, or event_id for one event with its full text.",
        }),
        "search_memories" => Some(ArgumentAlternativesRule {
            names: &["query", "memory_id"],
            exactly_one: true,
            next_action: "Pass query to search (mode=owner for what Tofu knows about the owner), or memory_id to open one item and why it is believed.",
        }),
        _ => None,
    }
}

/// Return the declaration tables the Python transport mirrors as module constants.
///
/// The tables live once here; `packages/tofu-core-rs/src/tools_catalog` fetches them at import
/// instead of maintaining a second copy that can drift.
pub fn contract_tables() -> Value {
    let mut retired = Map::new();
    for tool in [
        "execute",
        "search_memories",
        "search_skills",
        "read_tool_artifact",
        "search_tool_artifact",
        "edit_file",
        "timer_create",
    ] {
        retired.insert(tool.into(), json!(retired_arguments(tool)));
    }
    let mut never_clamp = Map::new();
    for tool in [
        "get_conversation",
        "update_task_progress",
        "dispatch_project_assignment",
        "review_project_work",
        "delegate_project_work",
    ] {
        never_clamp.insert(tool.into(), json!(never_clamp_params(tool)));
    }
    let mut display = Map::new();
    for tool in [
        "create_conversation",
        "delegate_project_work",
        "edit_file",
        "report_to_user",
    ] {
        display.insert(tool.into(), json!(display_text_params(tool)));
    }
    let mut long_content = Map::new();
    for tool in ["report_to_user", "send_project_message"] {
        long_content.insert(tool.into(), json!(long_content_params(tool)));
    }
    let mut alternatives = Map::new();
    for tool in [
        "execute",
        "update_task_progress",
        "browser_preview_page",
        "timer_create",
        "browser_download_url_to_server",
        "read_files",
        "search_files",
        "find_files",
        "channel_read",
        "search_memories",
    ] {
        let rule = argument_alternatives_rule(tool).expect("declared alternatives");
        alternatives.insert(
            tool.into(),
            json!({
                "names": rule.names,
                "exactly_one": rule.exactly_one,
                "next_action": rule.next_action,
            }),
        );
    }
    json!({
        "retired_arguments": retired,
        "never_clamp_params": never_clamp,
        "display_text_params": display,
        "long_content_params": long_content,
        "argument_alternatives": alternatives,
    })
}

pub fn check_argument_alternatives(tool_name: &str, value: &Value) -> ToolsResult<()> {
    let Some(rule) = argument_alternatives_rule(tool_name) else {
        return Ok(());
    };
    let Some(map) = value.as_object() else {
        return Ok(());
    };
    if tool_name == "update_task_progress" {
        let has_read = map.get("read").is_some_and(|v| !v.is_null());
        let has_tasks = map.get("tasks").is_some_and(|v| !v.is_null());
        let has_patch = map.get("changes").is_some_and(|v| !v.is_null())
            || (!has_tasks && map.get("remove_titles").is_some_and(|v| !v.is_null()))
            || map.get("prune_terminal") == Some(&Value::Bool(true))
            || map.get("prune_limits") == Some(&Value::Bool(true))
            || map.get("prune_statuses").is_some_and(|v| !v.is_null())
            || map.get("prune_orphaned_dispatches") == Some(&Value::Bool(true));
        let mut modes: Vec<&str> = Vec::new();
        if has_patch {
            modes.push("changes/prune/remove_titles");
        }
        if has_tasks {
            modes.push("tasks");
        }
        if has_read {
            modes.push("read");
        }
        if modes.is_empty() {
            return Err(ToolsError::contract_error(
                "missing_required_arguments",
                "Missing required arguments: exactly one of changes/remove_titles/prune_terminal/prune_limits/prune_statuses/prune_orphaned_dispatches, tasks, or read.",
                "$",
                true,
                rule.next_action,
            ));
        }
        if modes.len() > 1 {
            return Err(ToolsError::contract_error(
                "invalid_argument_value",
                format!(
                    "Pass only one of changes/prune/remove_titles, tasks, read; got {}.",
                    modes.join(", ")
                ),
                "$",
                true,
                rule.next_action,
            ));
        }
        return Ok(());
    }
    let given: Vec<&str> = rule
        .names
        .iter()
        .copied()
        .filter(|name| map.get(*name).is_some_and(|v| !v.is_null()))
        .collect();
    let choices = rule.names.join(", ");
    if given.is_empty() {
        let quantity = if rule.exactly_one {
            "exactly one"
        } else {
            "at least one"
        };
        return Err(ToolsError::contract_error(
            "missing_required_arguments",
            format!("Missing required arguments: {quantity} of {choices}."),
            "$",
            true,
            rule.next_action,
        ));
    }
    if rule.exactly_one && given.len() > 1 {
        return Err(ToolsError::contract_error(
            "invalid_argument_value",
            format!("Pass only one of {choices}; got {}.", given.join(", ")),
            "$",
            true,
            rule.next_action,
        ));
    }
    Ok(())
}

pub fn tool_schema_name(tool: &Value) -> String {
    let Some(map) = tool.as_object() else {
        return String::new();
    };
    if let Some(fn_name) = map
        .get("function")
        .and_then(Value::as_object)
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
    {
        if !fn_name.is_empty() {
            return fn_name.to_string();
        }
    }
    match map.get("name") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

pub fn provider_tool_definitions(tools: &[Value]) -> (Vec<Value>, bool) {
    let mut out = Vec::with_capacity(tools.len());
    let mut changed = false;
    for tool in tools {
        if let Some(map) = tool.as_object() {
            if PROVIDER_OMITTED_TOOL_FIELDS
                .iter()
                .any(|k| map.contains_key(*k))
            {
                let mut filtered = Map::with_capacity(map.len());
                for (k, v) in map {
                    if !PROVIDER_OMITTED_TOOL_FIELDS.contains(&k.as_str()) {
                        filtered.insert(k.clone(), v.clone());
                    }
                }
                out.push(Value::Object(filtered));
                changed = true;
                continue;
            }
        }
        out.push(tool.clone());
    }
    (out, changed)
}

pub fn encode_decoded_result_schema(value: &Value) -> ToolsResult<String> {
    if !value.is_object() {
        return Err(ToolsError::value_error(
            "decoded_result_schema must be an object",
        ));
    }
    let encoded = dump_python_json(value, true, true);
    if encoded.len() > MAX_DECODED_RESULT_SCHEMA_BYTES {
        return Err(ToolsError::value_error(
            "decoded_result_schema exceeds 32 KiB",
        ));
    }
    Ok(encoded)
}

pub fn clone_decoded_result_schema(value: &Value) -> ToolsResult<Value> {
    let encoded = encode_decoded_result_schema(value)?;
    serde_json::from_str(&encoded)
        .map_err(|_| ToolsError::value_error("decoded_result_schema must be finite JSON"))
}

pub fn decoded_result_description(description: &str, serialized_schema: &str) -> String {
    format!(
        "{description}\nSuccessful decoded JSON value (producer declaration; coverage/freshness unknown): {serialized_schema}"
    )
}

pub fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

pub fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn json_values_equal_python(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (na.as_i64(), nb.as_i64()) {
                return ia == ib;
            }
            if let (Some(ua), Some(ub)) = (na.as_u64(), nb.as_u64()) {
                return ua == ub;
            }
            match (na.as_f64(), nb.as_f64()) {
                (Some(fa), Some(fb)) => fa == fb,
                _ => na == nb,
            }
        }
        (Value::Bool(ba), Value::Number(nb)) | (Value::Number(nb), Value::Bool(ba)) => {
            // Python treats True == 1 and False == 0 in `in` membership tests
            let bv = if *ba { 1.0 } else { 0.0 };
            nb.as_f64() == Some(bv)
        }
        (Value::Array(aa), Value::Array(ab)) => {
            aa.len() == ab.len()
                && aa
                    .iter()
                    .zip(ab.iter())
                    .all(|(x, y)| json_values_equal_python(x, y))
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, v)| ob.get(k).is_some_and(|ov| json_values_equal_python(v, ov)))
        }
        _ => a == b,
    }
}

fn number_to_f64(value: &Value) -> Option<f64> {
    value.as_f64()
}

fn value_as_i64_coerced(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() {
            return Some(f as i64);
        }
    }
    if let Some(s) = v.as_str() {
        return s.parse::<i64>().ok();
    }
    None
}

pub fn validate_schema_value(
    value: &Value,
    schema: &Map<String, Value>,
    path: &str,
    content_paths: &HashSet<String>,
    allowed_extras: &HashSet<String>,
) -> ToolsResult<Value> {
    // 1. type check
    let expected_types: Vec<String> = match schema.get("type") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(Value::Null) | None => Vec::new(),
        Some(other) => vec![other.to_string()],
    };
    if !expected_types.is_empty() && !expected_types.iter().any(|t| matches_type(value, t)) {
        return Err(ToolsError::contract_error(
            "invalid_argument_type",
            format!(
                "Invalid type at {path}; expected {}, got {}.",
                expected_types.join(" | "),
                json_type_name(value)
            ),
            path,
            true,
            TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
        ));
    }

    // 2. enum check
    if let Some(en) = schema.get("enum") {
        let matched = en
            .as_array()
            .is_some_and(|arr| arr.iter().any(|cand| json_values_equal_python(value, cand)));
        if !matched {
            return Err(ToolsError::contract_error(
                "invalid_argument_value",
                format!("Invalid value at {path}."),
                path,
                true,
                TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
            ));
        }
    }

    // 3. string constraints
    if let Some(s) = value.as_str() {
        let char_len = s.chars().count();
        let minimum = schema
            .get("minLength")
            .and_then(value_as_i64_coerced)
            .unwrap_or(0);
        let maximum = schema.get("maxLength").and_then(value_as_i64_coerced);
        let allowed = match maximum {
            Some(max_val) => format!("{minimum}\u{2013}{max_val}"),
            None => format!(">= {minimum}"),
        };
        if (char_len as i64) < minimum {
            return Err(ToolsError::contract_error(
                "invalid_argument_length",
                format!("Invalid length at {path} (got {char_len} chars; allowed {allowed})."),
                path,
                true,
                format!("Send at least {minimum} characters in {path}."),
            ));
        }
        if let Some(limit) = maximum {
            if (char_len as i64) > limit {
                let over = (char_len as i64) - limit;
                let next_action = if content_paths.contains(path) {
                    format!(
                        "{path} is {over} characters over its {limit}-character limit. Split the text into several calls of at most {limit} characters, or write the details to a file and send its path instead."
                    )
                } else {
                    format!("Shorten {path} by at least {over} characters and resend.")
                };
                return Err(ToolsError::contract_error(
                    "invalid_argument_length",
                    format!("Invalid length at {path} (got {char_len} chars; allowed {allowed})."),
                    path,
                    true,
                    next_action,
                ));
            }
        }
        if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
            if let Ok(re) = Regex::new(pattern) {
                if !re.is_match(s) {
                    return Err(ToolsError::contract_error(
                        "invalid_argument_value",
                        format!("Value does not match the declared pattern at {path}."),
                        path,
                        true,
                        TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
                    ));
                }
            }
        }
    }

    // 4. numeric constraints
    if let Some(num_val) = number_to_f64(value) {
        if let Some(min_v) = schema.get("minimum") {
            if let Some(min_f) = number_to_f64(min_v) {
                if num_val < min_f {
                    return Err(ToolsError::contract_error(
                        "invalid_argument_value",
                        format!("Value below minimum at {path} (got {value}; allowed >= {min_v})."),
                        path,
                        true,
                        TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
                    ));
                }
            }
        }
        if let Some(max_v) = schema.get("maximum") {
            if let Some(max_f) = number_to_f64(max_v) {
                if num_val > max_f {
                    return Err(ToolsError::contract_error(
                        "invalid_argument_value",
                        format!("Value above maximum at {path} (got {value}; allowed <= {max_v})."),
                        path,
                        true,
                        TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
                    ));
                }
            }
        }
    }

    // 5. array constraints
    if let Some(arr) = value.as_array() {
        if let Some(least) = schema.get("minItems").and_then(value_as_i64_coerced) {
            if (arr.len() as i64) < least {
                return Err(ToolsError::contract_error(
                    "too_few_items",
                    format!(
                        "Too few items at {path} (got {} items; allowed >= {least}).",
                        arr.len()
                    ),
                    path,
                    true,
                    format!("Send at least {least} items in {path}."),
                ));
            }
        }
        if let Some(most) = schema.get("maxItems").and_then(value_as_i64_coerced) {
            if (arr.len() as i64) > most {
                let over = (arr.len() as i64) - most;
                return Err(ToolsError::contract_error(
                    "too_many_items",
                    format!(
                        "Too many items at {path} (got {} items; allowed <= {most}).",
                        arr.len()
                    ),
                    path,
                    true,
                    format!(
                        "Send at most {most} items in {path}: remove or merge at least {over}."
                    ),
                ));
            }
        }
        if let Some(child) = schema.get("items").and_then(Value::as_object) {
            let empty_extras = HashSet::new();
            let mut validated_items = Vec::with_capacity(arr.len());
            for (index, item) in arr.iter().enumerate() {
                validated_items.push(validate_schema_value(
                    item,
                    child,
                    &format!("{path}[{index}]"),
                    content_paths,
                    &empty_extras,
                )?);
            }
            return Ok(Value::Array(validated_items));
        }
    }

    // 6. object oneOf
    if let Some(obj) = value.as_object() {
        if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array) {
            if !one_of.is_empty() {
                let empty_extras = HashSet::new();
                let mut matched = Vec::new();
                let mut failures = Vec::new();
                for (index, branch) in one_of.iter().enumerate() {
                    let Some(branch_map) = branch.as_object() else {
                        continue;
                    };
                    match validate_schema_value(
                        value,
                        branch_map,
                        path,
                        content_paths,
                        &empty_extras,
                    ) {
                        Ok(_) => matched.push(index),
                        Err(err) => failures.push(err.message.clone()),
                    }
                }
                if matched.is_empty() {
                    return Err(ToolsError::contract_error(
                        "invalid_argument_value",
                        format!(
                            "No allowed target form matches at {path}. {}",
                            failures.join(" ")
                        ),
                        path,
                        true,
                        "Choose exactly one target form and remove the other form's fields.",
                    ));
                }
                if matched.len() > 1 {
                    return Err(ToolsError::contract_error(
                        "invalid_argument_value",
                        format!(
                            "Arguments match more than one target form at {path}; choose exactly one."
                        ),
                        path,
                        true,
                        "Choose exactly one target form and remove the other form's fields.",
                    ));
                }
            }
        }

        // 7. object properties / required / additionalProperties / defaults
        let properties = schema.get("properties").and_then(Value::as_object);
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            let missing: Vec<String> = required
                .iter()
                .filter_map(|item| {
                    let name = match item {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    match obj.get(&name) {
                        None | Some(Value::Null) => Some(name),
                        Some(_) => None,
                    }
                })
                .collect();
            if !missing.is_empty() {
                return Err(ToolsError::contract_error(
                    "missing_required_arguments",
                    format!("Missing required arguments: {}", missing.join(", ")),
                    path,
                    true,
                    TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
                ));
            }
        }
        if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
            let mut extras: Vec<String> = obj
                .keys()
                .filter(|k| {
                    !properties.is_some_and(|p| p.contains_key(*k)) && !allowed_extras.contains(*k)
                })
                .cloned()
                .collect();
            extras.sort();
            if !extras.is_empty() {
                return Err(ToolsError::contract_error(
                    "unknown_arguments",
                    format!("Unknown arguments: {}", extras.join(", ")),
                    path,
                    true,
                    TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
                ));
            }
        }
        let mut out = obj.clone();
        if let Some(props) = properties {
            let empty_extras = HashSet::new();
            for (key, child_val) in props {
                let Some(child_schema) = child_val.as_object() else {
                    continue;
                };
                if !out.contains_key(key) {
                    if let Some(default_val) = child_schema.get("default") {
                        out.insert(key.clone(), default_val.clone());
                    }
                }
                if let Some(existing) = out.get(key).cloned() {
                    let validated = validate_schema_value(
                        &existing,
                        child_schema,
                        &format!("{path}.{key}"),
                        content_paths,
                        &empty_extras,
                    )?;
                    out.insert(key.clone(), validated);
                }
            }
        }
        return Ok(Value::Object(out));
    }

    Ok(value.clone())
}

pub fn validate_contract_arguments(
    tool_name: &str,
    parameters: &Map<String, Value>,
    value: &Value,
) -> ToolsResult<Value> {
    let content_paths: HashSet<String> = long_content_params(tool_name)
        .iter()
        .map(|k| format!("$.{k}"))
        .collect();
    let allowed_extras: HashSet<String> = retired_arguments(tool_name)
        .iter()
        .map(|k| (*k).to_string())
        .collect();
    let validated = validate_schema_value(value, parameters, "$", &content_paths, &allowed_extras)?;
    if !validated.is_object() {
        return Err(ToolsError::contract_error(
            "invalid_argument_type",
            "Tool arguments must be an object.",
            "$",
            true,
            TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
        ));
    }
    check_argument_alternatives(tool_name, value)?;
    Ok(validated)
}

pub fn validate_tool_arguments_from_documents(
    documents_by_name: Option<&Map<String, Value>>,
    tool_name: &str,
    value: &Value,
) -> ToolsResult<Value> {
    let Some(docs) = documents_by_name else {
        if !value.is_object() {
            return Err(ToolsError::contract_error(
                "invalid_argument_type",
                "Tool arguments must be an object.",
                "$",
                true,
                TOOL_CONTRACT_DEFAULT_NEXT_ACTION,
            ));
        }
        return Ok(value.clone());
    };
    let Some(document) = docs.get(tool_name).and_then(Value::as_object) else {
        return Err(ToolsError::contract_error(
            "tool_contract_unavailable",
            format!("No executable ToolContractV2 is available for '{tool_name}'."),
            "$",
            true,
            "Search tools again and use a tool from the current tool epoch.",
        ));
    };
    if document.get("contractVersion").and_then(Value::as_str) != Some(TOOL_CONTRACT_VERSION) {
        return Err(ToolsError::contract_error(
            "invalid_tool_contract",
            format!("Unsupported execution contract for '{tool_name}'."),
            "$",
            false,
            "Do not execute this tool; report the contract error.",
        ));
    }
    let Some(schema) = document.get("arguments_schema").and_then(Value::as_object) else {
        return Err(ToolsError::contract_error(
            "invalid_tool_contract",
            format!("Execution contract for '{tool_name}' has no arguments schema."),
            "$",
            false,
            "Do not execute this tool; report the contract error.",
        ));
    };
    validate_contract_arguments(tool_name, schema, value)
}

#[allow(clippy::too_many_arguments)]
pub fn validate_and_resolve_contract(
    name: &str,
    parameters: &Value,
    permission: &str,
    idempotency: &str,
    ptc_eligible: bool,
    result_recovery: &str,
    decoded_result_schema: Option<&Value>,
    shell_command_argument: Option<&str>,
    effect_recovery: Option<&str>,
) -> ToolsResult<(String, Option<Value>)> {
    if !provider_safe_tool_name_re().is_match(name) {
        return Err(ToolsError::value_error(
            "tool contract name must use only ASCII letters, digits, underscores, or hyphens",
        ));
    }
    let Some(params_map) = parameters.as_object() else {
        return Err(ToolsError::value_error(
            "tool contract parameters must be an object",
        ));
    };
    let cloned_decoded = match decoded_result_schema {
        Some(v) if !v.is_null() => Some(clone_decoded_result_schema(v)?),
        _ => None,
    };
    if matches!(permission, "write" | "approval") && ptc_eligible {
        return Err(ToolsError::value_error(
            "write/approval tools cannot be PTC eligible",
        ));
    }
    if ptc_eligible && idempotency == "non_idempotent" {
        return Err(ToolsError::value_error(
            "non-idempotent tools cannot be PTC eligible",
        ));
    }
    if !matches!(result_recovery, "artifact" | "source" | "none") {
        return Err(ToolsError::value_error(
            "result_recovery must be artifact, source, or none",
        ));
    }
    let policy = match effect_recovery {
        Some(p) => p,
        None => {
            if permission == "read" && idempotency == "read_only" {
                "read_only"
            } else if idempotency == "idempotent" {
                "idempotent"
            } else {
                "reconcile"
            }
        }
    };
    if !matches!(policy, "read_only" | "idempotent" | "reconcile") {
        return Err(ToolsError::value_error("invalid effect recovery policy"));
    }
    if policy == "read_only" && (permission != "read" || idempotency != "read_only") {
        return Err(ToolsError::value_error(
            "read-only effect recovery requires a read-only contract",
        ));
    }
    if policy == "idempotent" && idempotency != "idempotent" {
        return Err(ToolsError::value_error(
            "idempotent effect recovery requires declared idempotency",
        ));
    }
    if let Some(arg) = shell_command_argument {
        let valid = !arg.is_empty()
            && params_map
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|props| props.get(arg))
                .and_then(Value::as_object)
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str)
                == Some("string");
        if !valid {
            return Err(ToolsError::value_error(
                "shell_command_argument must name a string parameter",
            ));
        }
    }
    Ok((policy.to_string(), cloned_decoded))
}

#[allow(clippy::too_many_arguments)]
pub fn build_search_document(
    name: &str,
    parameters: &Value,
    model_description: &str,
    search_metadata: &[String],
    detailed_help: &str,
    permission: &str,
    idempotency: &str,
    errors: &[Value],
    ptc_eligible: bool,
    namespace: &str,
    result_recovery: &str,
    decoded_result_schema: Option<&Value>,
    shell_command_argument: Option<&str>,
    effect_recovery: Option<&str>,
) -> ToolsResult<Value> {
    let (resolved_effect, cloned_decoded) = validate_and_resolve_contract(
        name,
        parameters,
        permission,
        idempotency,
        ptc_eligible,
        result_recovery,
        decoded_result_schema,
        shell_command_argument,
        effect_recovery,
    )?;
    let summary = model_description.trim();
    let help_src = if detailed_help.is_empty() {
        model_description
    } else {
        detailed_help
    };
    let mut doc = Map::new();
    doc.insert(
        "contractVersion".into(),
        Value::String(TOOL_CONTRACT_VERSION.into()),
    );
    doc.insert("name".into(), Value::String(name.into()));
    doc.insert("namespace".into(), Value::String(namespace.into()));
    doc.insert("summary".into(), Value::String(summary.into()));
    doc.insert("help".into(), Value::String(help_src.trim().into()));
    doc.insert(
        "aliases".into(),
        Value::Array(search_metadata.iter().cloned().map(Value::String).collect()),
    );
    doc.insert("arguments_schema".into(), parameters.clone());
    doc.insert("permission".into(), Value::String(permission.into()));
    doc.insert("idempotency".into(), Value::String(idempotency.into()));
    doc.insert("ptcEligible".into(), Value::Bool(ptc_eligible));
    doc.insert(
        "resultRecovery".into(),
        Value::String(result_recovery.into()),
    );
    doc.insert("effectRecovery".into(), Value::String(resolved_effect));
    doc.insert(
        "shellCommandArgument".into(),
        match shell_command_argument {
            Some(s) => Value::String(s.into()),
            None => Value::Null,
        },
    );
    doc.insert("errors".into(), Value::Array(errors.to_vec()));
    if let Some(ds) = cloned_decoded {
        doc.insert("decoded_result_schema".into(), ds);
    }
    Ok(Value::Object(doc))
}

#[allow(clippy::too_many_arguments)]
pub fn adapt_legacy_search_document(
    schema: &Value,
    namespace: &str,
    search_metadata: &[String],
    permission: &str,
    idempotency: &str,
    ptc_eligible: bool,
    result_recovery: &str,
    shell_command_argument: Option<&str>,
    effect_recovery: Option<&str>,
) -> ToolsResult<Value> {
    let function = schema
        .as_object()
        .and_then(|m| m.get("function"))
        .and_then(Value::as_object)
        .or_else(|| schema.as_object());
    let name = function
        .and_then(|f| f.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let description = function
        .and_then(|f| f.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let parameters = function
        .and_then(|f| f.get("parameters"))
        .filter(|p| p.is_object())
        .cloned()
        .unwrap_or_else(
            || json!({"type": "object", "properties": {}, "additionalProperties": false}),
        );
    let decoded = schema
        .as_object()
        .and_then(|m| m.get("decoded_result_schema"))
        .filter(|v| !v.is_null());
    build_search_document(
        name,
        &parameters,
        description,
        search_metadata,
        description,
        permission,
        idempotency,
        &[],
        ptc_eligible,
        namespace,
        result_recovery,
        decoded,
        shell_command_argument,
        effect_recovery,
    )
}

pub fn compile_execution_contract_documents(
    schemas: &[Value],
    authoritative: Option<&Map<String, Value>>,
    namespace: &str,
) -> ToolsResult<Map<String, Value>> {
    let mut documents = Map::new();
    for schema in schemas {
        let Some(map) = schema.as_object() else {
            continue;
        };
        let function = map
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(map);
        let name = function.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        if documents.contains_key(name) {
            return Err(ToolsError::value_error(format!(
                "duplicate executable tool contract: {name}"
            )));
        }
        let doc = if let Some(existing) = authoritative
            .and_then(|a| a.get(name))
            .and_then(Value::as_object)
        {
            let existing_name = existing.get("name").and_then(Value::as_str).unwrap_or("");
            if existing_name != name {
                return Err(ToolsError::value_error(format!(
                    "tool contract name mismatch for executable tool {name}"
                )));
            }
            Value::Object(existing.clone())
        } else {
            adapt_legacy_search_document(
                schema,
                namespace,
                &[],
                "read",
                "read_only",
                false,
                "artifact",
                None,
                Some("reconcile"),
            )?
        };
        documents.insert(name.to_string(), doc);
    }
    Ok(documents)
}

fn clamp_walk(
    value: &Value,
    schema: &Value,
    path: &str,
    log: &mut Vec<(String, String)>,
    truncatable: &HashSet<String>,
    top_key: &str,
) -> (Value, bool) {
    if value.is_boolean() {
        return (value.clone(), false);
    }
    let Some(schema_map) = schema.as_object() else {
        return (value.clone(), false);
    };
    if let Some(num_f) = number_to_f64(value) {
        if let Some(lo) = schema_map.get("minimum") {
            if let Some(lo_f) = number_to_f64(lo) {
                if num_f < lo_f {
                    log.push((path.to_string(), "clamp_minimum".to_string()));
                    return (lo.clone(), true);
                }
            }
        }
        if let Some(hi) = schema_map.get("maximum") {
            if let Some(hi_f) = number_to_f64(hi) {
                if num_f > hi_f {
                    log.push((path.to_string(), "clamp_maximum".to_string()));
                    return (hi.clone(), true);
                }
            }
        }
        return (value.clone(), false);
    }
    if let Some(s) = value.as_str() {
        if truncatable.contains(top_key) {
            if let Some(hi) = schema_map.get("maxLength").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
            }) {
                if hi >= 1 && (s.chars().count() as i64) > hi {
                    log.push((path.to_string(), "truncate_max_length".to_string()));
                    return (Value::String(shorten_display_text(s, hi)), true);
                }
            }
        }
        return (value.clone(), false);
    }
    if let Some(arr) = value.as_array() {
        if let Some(items) = schema_map.get("items") {
            if items.is_object() {
                let mut changed = false;
                let mut walked = Vec::with_capacity(arr.len());
                for (index, item) in arr.iter().enumerate() {
                    let (new_item, item_changed) = clamp_walk(
                        item,
                        items,
                        &format!("{path}[{index}]"),
                        log,
                        truncatable,
                        top_key,
                    );
                    if item_changed {
                        changed = true;
                    }
                    walked.push(new_item);
                }
                if changed {
                    return (Value::Array(walked), true);
                }
            }
        }
        return (value.clone(), false);
    }
    if let Some(obj) = value.as_object() {
        if let Some(props) = schema_map.get("properties").and_then(Value::as_object) {
            let mut changed = false;
            let mut out = obj.clone();
            for (key, child) in props {
                if let Some(existing) = out.get(key).cloned() {
                    if child.is_object() {
                        let (new_val, child_changed) = clamp_walk(
                            &existing,
                            child,
                            &format!("{path}.{key}"),
                            log,
                            truncatable,
                            top_key,
                        );
                        if child_changed {
                            changed = true;
                            out.insert(key.clone(), new_val);
                        }
                    }
                }
            }
            if changed {
                return (Value::Object(out), true);
            }
        }
        return (value.clone(), false);
    }
    (value.clone(), false)
}

pub fn clamp_arguments_to_schema(
    value: &Value,
    schema: &Value,
    truncatable: &HashSet<String>,
    clamp_exempt: &HashSet<String>,
) -> (Value, Vec<(String, String)>, bool) {
    let mut log: Vec<(String, String)> = Vec::new();
    let (Some(obj), Some(schema_map)) = (value.as_object(), schema.as_object()) else {
        return (value.clone(), log, false);
    };
    if schema_map
        .get("oneOf")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
    {
        return (value.clone(), log, false);
    }
    let Some(props) = schema_map.get("properties").and_then(Value::as_object) else {
        return (value.clone(), log, false);
    };
    let mut changed = false;
    let mut out = obj.clone();
    for (key, child) in props {
        if clamp_exempt.contains(key) || !child.is_object() {
            continue;
        }
        if let Some(existing) = out.get(key).cloned() {
            let (new_val, item_changed) = clamp_walk(
                &existing,
                child,
                &format!("$.{key}"),
                &mut log,
                truncatable,
                key,
            );
            if item_changed {
                changed = true;
                out.insert(key.clone(), new_val);
            }
        }
    }
    if changed {
        (Value::Object(out), log, true)
    } else {
        (value.clone(), log, false)
    }
}

pub fn clamp_tool_arguments_from_documents(
    documents_by_name: Option<&Map<String, Value>>,
    tool_name: &str,
    value: &Value,
) -> (Value, Vec<(String, String)>, bool) {
    let Some(docs) = documents_by_name else {
        return (value.clone(), Vec::new(), false);
    };
    let Some(doc) = docs.get(tool_name).and_then(Value::as_object) else {
        return (value.clone(), Vec::new(), false);
    };
    if doc.get("contractVersion").and_then(Value::as_str) != Some(TOOL_CONTRACT_VERSION) {
        return (value.clone(), Vec::new(), false);
    }
    let Some(schema) = doc.get("arguments_schema") else {
        return (value.clone(), Vec::new(), false);
    };
    if !schema.is_object() {
        return (value.clone(), Vec::new(), false);
    }
    let truncatable: HashSet<String> = display_text_params(tool_name)
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let clamp_exempt: HashSet<String> = never_clamp_params(tool_name)
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    clamp_arguments_to_schema(value, schema, &truncatable, &clamp_exempt)
}

/// Pure effect-recovery policy (`packages/tofu-core-rs/src/tools_catalog`).
pub fn effect_recovery_policy(documents: &Value, tool_name: &str) -> &'static str {
    let Some(document) = documents
        .as_object()
        .and_then(|m| m.get(tool_name))
        .and_then(Value::as_object)
    else {
        return "reconcile";
    };
    if document.get("name").and_then(Value::as_str) != Some(tool_name) {
        return "reconcile";
    }
    let policy = document.get("effectRecovery").and_then(Value::as_str);
    let perm = document.get("permission").and_then(Value::as_str);
    let idem = document.get("idempotency").and_then(Value::as_str);
    if policy == Some("read_only") && perm == Some("read") && idem == Some("read_only") {
        return "read_only";
    }
    if policy == Some("idempotent") && idem == Some("idempotent") {
        return "idempotent";
    }
    "reconcile"
}

/// Bounded-wait deadline derivation (`packages/tofu-core-rs/src/tools_catalog`).
pub fn declared_wait_seconds(
    tool_schema: &Value,
    arguments: Option<&Map<String, Value>>,
) -> ToolsResult<Option<f64>> {
    let function = tool_schema
        .as_object()
        .and_then(|m| m.get("function"))
        .and_then(Value::as_object)
        .or_else(|| tool_schema.as_object());
    let Some(func_map) = function else {
        return Ok(None);
    };
    let tool_name = func_map
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let Some(props) = func_map
        .get("parameters")
        .and_then(Value::as_object)
        .and_then(|p| p.get("properties"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let mut best: Option<f64> = None;
    for (name, param) in props {
        if !WAIT_PARAMETERS.contains(&name.as_str()) {
            continue;
        }
        let Some(pm) = param.as_object() else {
            continue;
        };
        let ptype = pm.get("type").and_then(Value::as_str);
        if !matches!(ptype, Some("integer" | "number")) {
            continue;
        }
        let Some(max_val) = pm.get("maximum") else {
            continue;
        };
        if max_val.is_null() {
            continue;
        }
        let maximum = match max_val.as_f64() {
            Some(f) if f.is_finite() => f,
            _ => {
                return Err(ToolsError::value_error(format!(
                    "{tool_name} wait parameter {name} lacks a finite maximum"
                )));
            }
        };
        let requested = match arguments {
            None => maximum,
            Some(args) => {
                let raw = args
                    .get(name)
                    .or_else(|| pm.get("default"))
                    .and_then(Value::as_f64);
                match raw {
                    Some(v) => v,
                    None => {
                        // Absent default -> 0.0; explicit non-numeric (or bool) -> maximum
                        if args.contains_key(name) || pm.contains_key("default") {
                            maximum
                        } else {
                            0.0
                        }
                    }
                }
            }
        };
        let clamped = requested.max(0.0).min(maximum);
        best = Some(match best {
            Some(prev) => prev.max(clamped),
            None => clamped,
        });
    }
    Ok(best)
}

pub fn wait_execution_timeout_ms(
    tool_schema: &Value,
    arguments: Option<&Map<String, Value>>,
) -> ToolsResult<Option<u64>> {
    let Some(wait_s) = declared_wait_seconds(tool_schema, arguments)? else {
        return Ok(None);
    };
    if wait_s <= 0.0 {
        return Ok(None);
    }
    let ms = (wait_s * 1000.0).ceil() as u64 + TOOL_WAIT_COMPLETION_ALLOWANCE_MS;
    Ok(Some(ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_display_text_respects_unicode_and_words() {
        assert_eq!(
            shorten_display_text("hello world example", 12),
            "hello world\u{2026}"
        );
        assert_eq!(
            shorten_display_text("hello world example", 10),
            "hello\u{2026}"
        );
        assert_eq!(
            shorten_display_text("你好世界测试文本", 5),
            "你好世界\u{2026}"
        );
        assert_eq!(shorten_display_text("short", 10), "short");
    }

    #[test]
    fn validates_and_clamps_arguments() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 10},
                "title": {"type": "string", "maxLength": 10}
            },
            "required": ["limit"],
            "additionalProperties": false
        });
        let trunc: HashSet<String> = ["title".to_string()].into_iter().collect();
        let exempt = HashSet::new();
        let (clamped, repairs, changed) = clamp_arguments_to_schema(
            &json!({"limit": 99, "title": "hello world long"}),
            &schema,
            &trunc,
            &exempt,
        );
        assert!(changed);
        assert_eq!(clamped["limit"], 10);
        assert_eq!(repairs.len(), 2);

        let validated =
            validate_contract_arguments("demo", schema.as_object().unwrap(), &clamped).unwrap();
        assert_eq!(validated["limit"], 10);
    }

    #[test]
    fn contract_tables_match_the_enforcement_functions() {
        let tables = contract_tables();
        assert_eq!(tables["retired_arguments"]["execute"], json!(["execution"]));
        assert_eq!(
            tables["never_clamp_params"]["delegate_project_work"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            tables["display_text_params"]["edit_file"],
            json!(["description"])
        );
        assert_eq!(
            tables["long_content_params"]["send_project_message"],
            json!(["content"])
        );
        assert_eq!(
            tables["argument_alternatives"]["read_files"]["names"],
            json!(["path", "reads"])
        );
        assert_eq!(
            tables["argument_alternatives"]["update_task_progress"]["exactly_one"],
            true
        );
        assert_eq!(
            tables["argument_alternatives"]["read_files"]["next_action"],
            argument_alternatives_rule("read_files")
                .unwrap()
                .next_action
        );
    }

    #[test]
    fn update_task_progress_argument_modes_accept_prune_limits_and_keep_gates() {
        for args in [
            json!({"prune_limits": true}),
            json!({"prune_terminal": true}),
            json!({"prune_orphaned_dispatches": true}),
            json!({"prune_statuses": ["cancelled"]}),
            json!({"remove_titles": ["A"]}),
            json!({"changes": []}),
            json!({"read": {}}),
        ] {
            assert!(
                check_argument_alternatives("update_task_progress", &args).is_ok(),
                "patch/read mode must be accepted: {args}"
            );
        }
        let missing = check_argument_alternatives("update_task_progress", &json!({})).unwrap_err();
        assert_eq!(missing.code.as_deref(), Some("missing_required_arguments"));
        assert!(
            missing.message.contains("prune_limits"),
            "{}",
            missing.message
        );
        let both = check_argument_alternatives(
            "update_task_progress",
            &json!({"prune_limits": true, "tasks": [], "summary": "S"}),
        )
        .unwrap_err();
        assert_eq!(both.code.as_deref(), Some("invalid_argument_value"));
        assert!(both.message.contains("prune"), "{}", both.message);
    }

    #[test]
    fn wait_timeout_derivation() {
        let schema = json!({
            "function": {
                "name": "poll",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "wait_s": {"type": "number", "maximum": 60, "default": 0}
                    }
                }
            }
        });
        assert_eq!(
            wait_execution_timeout_ms(&schema, None).unwrap(),
            Some(120_000)
        );
        let mut args = Map::new();
        args.insert("wait_s".into(), json!(0));
        assert_eq!(
            wait_execution_timeout_ms(&schema, Some(&args)).unwrap(),
            None
        );
    }
}
