//! Tool-result card metadata formatter (`format_tool_result`) for rich frontend renderers.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::util::{as_int_like, is_truthy, truncate_chars, value_to_py_str};

use super::start::format_execute_query;
use super::{first_nonempty, get_trimmed, normalize_args_object, short_url, ToolResultDisplay};

/// Format structured result-card metadata and extra round fields for a settled tool call.
pub fn format_tool_result(
    tool_name: &str,
    args: &Value,
    output: &str,
    is_error: bool,
) -> ToolResultDisplay {
    let args_map = normalize_args_object(args);

    match tool_name {
        "search_tools" => format_search_tools_result(output),
        "execute" | "execute_tools" | "execute_program" => {
            format_execute_result(tool_name, &args_map, is_error)
        }
        "run_command" | "code_exec" => format_command_result(&args_map, output, is_error),
        "write_file" | "edit_file" | "multi_edit" | "apply_diff" | "apply_diffs"
        | "insert_content" | "insert_contents" | "apply_patch" | "delete_file" | "move_file" => {
            format_write_edit_result(tool_name, &args_map, output, is_error)
        }
        "web_search" => format_web_search_result(output),
        "web_fetch" | "fetch_url" => format_web_fetch_result(&args_map, output, is_error),
        "todo_write" => format_todo_write_result(&args_map, output, is_error),
        "spawn_agents" | "spawn_subagent" => format_spawn_agents_result(output),
        name if name.starts_with("browser_") => {
            format_browser_result(name, &args_map, output, is_error)
        }
        _ => ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        },
    }
}

// ── search_tools ─────────────────────────────────────────────────────────────

fn schema_type_label(schema: &Value) -> String {
    let Some(obj) = schema.as_object() else {
        return "value".to_string();
    };
    if let Some(raw_type) = obj.get("type") {
        if let Some(arr) = raw_type.as_array() {
            let types: Vec<String> = arr
                .iter()
                .filter(|v| v.as_str() != Some("null"))
                .map(value_to_py_str)
                .collect();
            return if types.is_empty() {
                "value".to_string()
            } else {
                types.join(" | ")
            };
        }
        if is_truthy(Some(raw_type)) {
            return value_to_py_str(raw_type);
        }
    }
    if obj.contains_key("enum") {
        return "enum".to_string();
    }
    if obj.contains_key("oneOf") || obj.contains_key("anyOf") {
        return "variant".to_string();
    }
    "value".to_string()
}

#[derive(Default)]
struct TsScanState {
    paren: usize,
    brace: usize,
    bracket: usize,
    angle: usize,
    quote: Option<char>,
    escaped: bool,
    prev: Option<char>,
}

impl TsScanState {
    fn is_top_level(&self) -> bool {
        self.quote.is_none()
            && self.paren == 0
            && self.brace == 0
            && self.bracket == 0
            && self.angle == 0
    }

    fn step(&mut self, ch: char) {
        if let Some(q) = self.quote {
            if self.escaped {
                self.escaped = false;
            } else if ch == '\\' {
                self.escaped = true;
            } else if ch == q {
                self.quote = None;
            }
            self.prev = Some(ch);
            return;
        }
        match ch {
            '"' | '\'' => self.quote = Some(ch),
            '(' => self.paren += 1,
            ')' => self.paren = self.paren.saturating_sub(1),
            '{' => self.brace += 1,
            '}' => self.brace = self.brace.saturating_sub(1),
            '[' => self.bracket += 1,
            ']' => self.bracket = self.bracket.saturating_sub(1),
            '<' => self.angle += 1,
            '>' if self.prev != Some('=') => self.angle = self.angle.saturating_sub(1),
            _ => {}
        }
        self.prev = Some(ch);
    }
}

fn find_matching_paren(sig: &str, open_idx: usize) -> Option<usize> {
    let mut state = TsScanState {
        paren: 1,
        ..TsScanState::default()
    };
    let rest = sig.get(open_idx + 1..)?;
    for (rel_idx, ch) in rest.char_indices() {
        state.step(ch);
        if state.quote.is_none() && state.paren == 0 {
            return Some(open_idx + 1 + rel_idx);
        }
    }
    None
}

fn split_top_level_commas(params: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut state = TsScanState::default();
    let mut start = 0usize;
    for (idx, ch) in params.char_indices() {
        if ch == ',' && state.is_top_level() {
            let part = params[start..idx].trim();
            if !part.is_empty() {
                out.push(part);
            }
            start = idx + ch.len_utf8();
        }
        state.step(ch);
    }
    let tail = params[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn find_top_level_colon(segment: &str) -> Option<usize> {
    let mut state = TsScanState::default();
    for (idx, ch) in segment.char_indices() {
        if ch == ':' && state.is_top_level() {
            return Some(idx);
        }
        state.step(ch);
    }
    None
}

fn strip_top_level_default(raw_type: &str) -> &str {
    let mut state = TsScanState::default();
    let mut iter = raw_type.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if ch == '=' && state.is_top_level() {
            let prev_ok = !matches!(state.prev, Some('=' | '!' | '<' | '>'));
            let next_ok = !matches!(iter.peek().map(|&(_, c)| c), Some('=' | '>'));
            if prev_ok && next_ok {
                return raw_type[..idx].trim();
            }
        }
        state.step(ch);
    }
    raw_type.trim()
}

/// Parse a compact TypeScript tool signature emitted by `gateway_search`
/// (`name(a: string, b?: number = 1, opts?: { x: number, y: "a, b" }) — brief`)
/// into `(arguments, optional_brief)`.
fn parse_compact_ts_signature(sig: &str) -> (Vec<Value>, Option<String>) {
    let trimmed = sig.trim();
    let Some(open_idx) = trimmed.find('(') else {
        return (Vec::new(), None);
    };
    let Some(close_idx) = find_matching_paren(trimmed, open_idx) else {
        return (Vec::new(), None);
    };
    let params_str = &trimmed[open_idx + 1..close_idx];
    let mut arguments = Vec::new();
    for segment in split_top_level_commas(params_str) {
        let (raw_name, raw_type) = match find_top_level_colon(segment) {
            Some(colon_idx) => (&segment[..colon_idx], &segment[colon_idx + 1..]),
            None => (segment, ""),
        };
        let raw_name = raw_name.trim();
        let (name_part, required) = match raw_name.strip_suffix('?') {
            Some(stripped) => (stripped.trim(), false),
            None => (raw_name, true),
        };
        let arg_name = name_part.trim_matches('"').trim();
        if arg_name.is_empty() {
            continue;
        }
        let type_str = strip_top_level_default(raw_type);
        let type_label = if type_str.is_empty() {
            "value"
        } else {
            type_str
        };
        arguments.push(json!({
            "name": arg_name,
            "type": type_label,
            "required": required,
        }));
    }
    let tail = trimmed[close_idx + 1..].trim();
    let brief = tail
        .strip_prefix('\u{2014}')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (arguments, brief)
}

fn format_search_tools_result(output: &str) -> ToolResultDisplay {
    let Ok(parsed) = serde_json::from_str::<Value>(output.trim()) else {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    };
    let Some(obj) = parsed.as_object() else {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    };

    let mut rows: Vec<Value> = Vec::new();
    let items_arr = obj
        .get("items")
        .or_else(|| obj.get("results"))
        .and_then(Value::as_array);

    if let Some(items) = items_arr {
        for item in items {
            let Some(iobj) = item.as_object() else {
                continue;
            };
            let name = iobj
                .get("name")
                .or_else(|| iobj.get("toolName"))
                .filter(|v| is_truthy(Some(*v)))
                .map(value_to_py_str)
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let signature = iobj
                .get("signature")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let schema = iobj
                .get("arguments_schema")
                .or_else(|| iobj.get("parameters"))
                .and_then(Value::as_object);
            let props = schema
                .and_then(|s| s.get("properties"))
                .and_then(Value::as_object);
            let required: HashSet<String> = schema
                .and_then(|s| s.get("required"))
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            let mut arguments: Vec<Value> = Vec::new();
            let mut parsed_sig_brief: Option<String> = None;
            let mut sig_parsed = false;
            if let Some(pmap) = props {
                for (arg_name, arg_schema) in pmap {
                    arguments.push(json!({
                        "name": arg_name,
                        "type": schema_type_label(arg_schema),
                        "required": required.contains(arg_name),
                    }));
                }
            } else if schema.is_none() {
                if let Some(sig) = signature {
                    let (parsed_args, brief) = parse_compact_ts_signature(sig);
                    arguments = parsed_args;
                    parsed_sig_brief = brief;
                    sig_parsed = true;
                }
            }
            let ns = {
                let n = iobj
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if n.is_empty() {
                    "general".to_string()
                } else {
                    n.to_string()
                }
            };
            let snippet = {
                let explicit = ["summary", "description", "snippet"]
                    .iter()
                    .find_map(|key| {
                        iobj.get(*key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                if let Some(text) = explicit {
                    text.to_string()
                } else if let Some(sig) = signature {
                    let brief = if sig_parsed {
                        parsed_sig_brief
                    } else {
                        parse_compact_ts_signature(sig).1
                    };
                    brief.unwrap_or_else(|| sig.to_string())
                } else {
                    String::new()
                }
            };
            let mut row = json!({
                "type": "tool_catalog_match",
                "toolName": name,
                "title": name,
                "namespace": ns,
                "snippet": snippet,
                "arguments": arguments,
            });
            if let Some(sig) = signature {
                row["signature"] = Value::String(sig.to_string());
            }
            if let Some(score) = iobj.get("score").filter(|v| !v.is_null()) {
                row["score"] = score.clone();
            }
            rows.push(row);
        }
    }

    let tool_names_arr = obj.get("tool_names").and_then(Value::as_array);
    if items_arr.is_none_or(Vec::is_empty) {
        if let Some(tool_names) = tool_names_arr.filter(|arr| !arr.is_empty()) {
            let prefix = obj.get("prefix").and_then(Value::as_str).unwrap_or("");
            let ns = obj
                .get("namespace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("general");
            for entry in tool_names {
                let Some(short) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let full_name = format!("{prefix}{short}");
                rows.push(json!({
                    "type": "tool_catalog_match",
                    "toolName": full_name,
                    "title": full_name,
                    "namespace": ns,
                    "snippet": "",
                    "arguments": [],
                }));
            }
        }
    }

    let avails_arr = obj
        .get("capability_availability")
        .or_else(|| obj.get("availability"))
        .and_then(Value::as_array);
    if let Some(avails) = avails_arr {
        for av in avails {
            let Some(aobj) = av.as_object() else {
                continue;
            };
            let Some(ns) = aobj.get("namespace").filter(|v| is_truthy(Some(*v))) else {
                continue;
            };
            let rc = aobj
                .get("reason_code")
                .or_else(|| aobj.get("reasonCode"))
                .cloned()
                .unwrap_or(Value::String(String::new()));
            let msg = aobj
                .get("message")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            let hint = aobj
                .get("recovery_hint")
                .or_else(|| aobj.get("recoveryHint"))
                .cloned()
                .unwrap_or(Value::String(String::new()));
            rows.push(json!({
                "type": "tool_catalog_availability",
                "namespace": ns,
                "reasonCode": rc,
                "message": msg,
                "recoveryHint": hint,
            }));
        }
    }

    let has_catalog_shape = items_arr.is_some()
        || tool_names_arr.is_some()
        || avails_arr.is_some()
        || obj.contains_key("total")
        || obj.contains_key("next_cursor")
        || obj.contains_key("fail_open");
    if !has_catalog_shape {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    }

    let total = as_int_like(obj.get("total")).unwrap_or(rows.len() as i64);
    let mut extra_fields = Map::new();
    extra_fields.insert("toolSearchTotal".to_string(), json!(total));
    extra_fields.insert(
        "toolSearchNextCursor".to_string(),
        obj.get("next_cursor")
            .or_else(|| obj.get("nextCursor"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    extra_fields.insert(
        "toolSearchFailOpen".to_string(),
        Value::Bool(is_truthy(
            obj.get("fail_open").or_else(|| obj.get("failOpen")),
        )),
    );

    ToolResultDisplay {
        query_override: None,
        results: Some(rows),
        extra_fields,
    }
}

// ── execute / execute_tools / execute_program ────────────────────────────────

fn format_execute_result(
    tool_name: &str,
    args: &Map<String, Value>,
    is_error: bool,
) -> ToolResultDisplay {
    let title = format_execute_query(tool_name, args);
    let badge = if is_error {
        "tool gateway error"
    } else {
        "tool gateway"
    };
    ToolResultDisplay {
        query_override: None,
        results: Some(vec![json!({
            "type": "tool_gateway",
            "toolName": tool_name,
            "title": title,
            "badge": badge,
        })]),
        extra_fields: Map::new(),
    }
}

// ── run_command / code_exec ──────────────────────────────────────────────────

fn parse_trailing_exit_code(text: &str) -> Option<i64> {
    let pos = text.rfind("[exit code:")?;
    let after = &text[pos + "[exit code:".len()..];
    let end = after.find(']')?;
    after[..end].trim().parse::<i64>().ok()
}

fn parse_outcome_json(text: &str) -> Option<Map<String, Value>> {
    let pos = text.rfind("[outcome:")?;
    let after = &text[pos + "[outcome:".len()..];
    let end = after.rfind(']')?;
    let candidate = after[..end].trim();
    match serde_json::from_str::<Value>(candidate).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn extract_background_command_id(text: &str) -> Option<String> {
    for marker in ["command_id=", "commandId\":", "command_id\":"] {
        if let Some(pos) = text.find(marker) {
            let after = text[pos + marker.len()..].trim_start_matches([' ', '"', '\'']);
            let token: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    // Look for standalone `bg_<12 hex>` handle
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 15 <= bytes.len() {
        if &bytes[i..i + 3] == b"bg_"
            && bytes[i + 3..i + 15]
                .iter()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Some(text[i..i + 15].to_string());
        }
        i += 1;
    }
    None
}

fn format_command_result(
    args: &Map<String, Value>,
    output: &str,
    is_error: bool,
) -> ToolResultDisplay {
    let command = first_nonempty(args, &["command", "code"]);
    let description = get_trimmed(args, "description");

    let mut exit_code: Option<Value> = None;
    let mut timed_out = false;
    let mut interrupted = false;
    let mut backgrounded = false;
    let mut bg_command_id: Option<String> = None;

    // 1. JSON output shape (e.g. direct background receipt or structured command envelope)
    let trimmed = output.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(ec) = obj
                .get("exitCode")
                .or_else(|| obj.get("exit_code"))
                .filter(|v| !v.is_null())
            {
                if ec.as_str() == Some("background") {
                    backgrounded = true;
                }
                exit_code = Some(ec.clone());
            }
            if is_truthy(obj.get("timedOut").or_else(|| obj.get("timed_out"))) {
                timed_out = true;
            }
            if is_truthy(obj.get("interrupted").or_else(|| obj.get("cancelled"))) {
                interrupted = true;
            }
            if is_truthy(obj.get("backgrounded").or_else(|| obj.get("background"))) {
                backgrounded = true;
            }
            if let Some(cid) = obj
                .get("commandId")
                .or_else(|| obj.get("command_id"))
                .or_else(|| obj.get("backgroundCommandId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                bg_command_id = Some(cid.to_string());
            }
        }
    }

    // 2. `[outcome: {...}]` footer emitted by Rust `CommandOutcome::format_tool_output`
    if let Some(outcome) = parse_outcome_json(output) {
        if is_truthy(outcome.get("timed_out")) {
            timed_out = true;
        }
        if is_truthy(outcome.get("cancelled")) {
            interrupted = true;
        }
        if exit_code.is_none() {
            if let Some(ec) = outcome.get("exit_code").filter(|v| !v.is_null()) {
                exit_code = Some(ec.clone());
            }
        }
    }

    // 3. Text markers
    if output.contains("[backgrounded:") || output.contains("[Running in background") {
        backgrounded = true;
    }
    if output.contains("[Command timed out]") {
        timed_out = true;
    }
    if output.contains("[Command interrupted by") || output.contains("[Command cancelled]") {
        interrupted = true;
    }
    if exit_code.is_none() {
        if let Some(code) = parse_trailing_exit_code(output) {
            exit_code = Some(json!(code));
        }
    }
    if backgrounded && bg_command_id.is_none() {
        bg_command_id = extract_background_command_id(output);
    }

    let final_exit_code = if backgrounded {
        Value::String("background".to_string())
    } else if timed_out {
        Value::String("timeout".to_string())
    } else if interrupted {
        exit_code.unwrap_or_else(|| Value::String("interrupted".to_string()))
    } else if let Some(ec) = exit_code {
        ec
    } else if is_error {
        Value::String("?".to_string())
    } else {
        json!(0)
    };

    let badge = if backgrounded {
        "background".to_string()
    } else if timed_out {
        "timeout".to_string()
    } else if interrupted {
        "interrupted".to_string()
    } else if let Some(n) = final_exit_code.as_i64() {
        format!("exit {n}")
    } else if is_error {
        "failed".to_string()
    } else {
        format!("exit {}", value_to_py_str(&final_exit_code))
    };

    let mut meta = Map::new();
    meta.insert("command".to_string(), Value::String(command));
    if !description.is_empty() {
        meta.insert("description".to_string(), Value::String(description));
    }
    meta.insert("exitCode".to_string(), final_exit_code);
    meta.insert("timedOut".to_string(), Value::Bool(timed_out));
    meta.insert("interrupted".to_string(), Value::Bool(interrupted));
    meta.insert("backgrounded".to_string(), Value::Bool(backgrounded));
    meta.insert("badge".to_string(), Value::String(badge));
    if let Some(cid) = bg_command_id {
        meta.insert("backgroundCommandId".to_string(), Value::String(cid));
    }

    ToolResultDisplay {
        query_override: None,
        results: Some(vec![Value::Object(meta)]),
        extra_fields: Map::new(),
    }
}

// ── write_file / edit_file / multi_edit / apply_diff / ... ───────────────────

fn extract_primary_write_path(args: &Map<String, Value>) -> String {
    let direct = first_nonempty(args, &["path", "file_path", "to", "destination", "from"]);
    if !direct.is_empty() {
        return direct;
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        for e in edits {
            if let Some(p) = e
                .as_object()
                .and_then(|eo| eo.get("path"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return p.to_string();
            }
        }
    }
    String::new()
}

fn extract_edit_summaries(output: &str) -> Option<Vec<Value>> {
    let trimmed = output.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            if let Some(arr) = obj
                .get("editSummaries")
                .or_else(|| obj.get("edit_summaries"))
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                return Some(arr.clone());
            }
        }
    }
    // Parse indexed `[N] OK/FAIL/SKIP ...` outcome lines matching tool-result-presentation.ts
    let mut rows = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some(close) = rest.find(']') else {
            continue;
        };
        if rest[..close].is_empty() || !rest[..close].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let after = rest[close + 1..].trim_start();
        let (status, body) = if let Some(b) = after.strip_prefix("OK") {
            ("ok", b.trim_start_matches([':', ' ']))
        } else if let Some(b) = after.strip_prefix("FAIL") {
            ("error", b.trim_start_matches([':', ' ']))
        } else if let Some(b) = after.strip_prefix("SKIP") {
            ("skipped", b.trim_start_matches([':', ' ']))
        } else {
            continue;
        };
        let path_token = body
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches(':');
        let mut entry = Map::new();
        if !path_token.is_empty() && !path_token.starts_with('[') {
            entry.insert("path".to_string(), Value::String(path_token.to_string()));
        }
        entry.insert("status".to_string(), Value::String(status.to_string()));
        if !body.is_empty() {
            entry.insert(
                "detail".to_string(),
                Value::String(truncate_chars(body, 200)),
            );
        }
        rows.push(Value::Object(entry));
    }
    if rows.is_empty() {
        None
    } else {
        Some(rows)
    }
}

fn format_write_edit_result(
    tool_name: &str,
    args: &Map<String, Value>,
    output: &str,
    is_error: bool,
) -> ToolResultDisplay {
    let mut meta = Map::new();
    meta.insert("writeOk".to_string(), Value::Bool(!is_error));
    let path = extract_primary_write_path(args);
    if !path.is_empty() {
        meta.insert("path".to_string(), Value::String(path));
    }
    let edit_summaries = extract_edit_summaries(output);
    let badge = if let Some(ref summaries) = edit_summaries {
        let ok = summaries
            .iter()
            .filter(|s| s.get("status").and_then(Value::as_str) == Some("ok"))
            .count();
        let unit = if tool_name == "insert_contents" {
            "insertions"
        } else {
            "edits"
        };
        format!("{ok}/{} {unit}", summaries.len())
    } else if is_error {
        "error".to_string()
    } else {
        "ok".to_string()
    };
    meta.insert("badge".to_string(), Value::String(badge));
    if let Some(summaries) = edit_summaries {
        meta.insert("editSummaries".to_string(), Value::Array(summaries));
    }
    ToolResultDisplay {
        query_override: None,
        results: Some(vec![Value::Object(meta)]),
        extra_fields: Map::new(),
    }
}

// ── web_search / web_fetch / fetch_url ───────────────────────────────────────

fn normalize_web_result_row(obj: &Map<String, Value>, default_fetched: bool) -> Option<Value> {
    let url = obj
        .get("url")
        .or_else(|| obj.get("href"))
        .or_else(|| obj.get("link"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let snippet = obj
        .get("snippet")
        .or_else(|| obj.get("description"))
        .or_else(|| obj.get("excerpt"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if url.is_empty() && title.is_empty() && snippet.is_empty() {
        return None;
    }
    let source = obj
        .get("source")
        .or_else(|| obj.get("engine"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let fetched = obj
        .get("fetched")
        .and_then(Value::as_bool)
        .unwrap_or(default_fetched);
    let fetched_chars = as_int_like(
        obj.get("fetchedChars")
            .or_else(|| obj.get("fetched_chars"))
            .or_else(|| obj.get("chars"))
            .or_else(|| obj.get("content_length")),
    )
    .or_else(|| {
        obj.get("content")
            .and_then(Value::as_str)
            .map(|c| c.chars().count() as i64)
    });

    let mut row = Map::new();
    row.insert(
        "title".to_string(),
        Value::String(if !title.is_empty() {
            title
        } else if !url.is_empty() {
            short_url(&url, 60)
        } else {
            "(untitled)".to_string()
        }),
    );
    row.insert("url".to_string(), Value::String(url));
    row.insert("snippet".to_string(), Value::String(snippet));
    row.insert("source".to_string(), Value::String(source));
    row.insert("fetched".to_string(), Value::Bool(fetched));
    if let Some(chars) = fetched_chars {
        row.insert("fetchedChars".to_string(), json!(chars));
    }
    Some(Value::Object(row))
}

fn parse_plain_web_search_rows(output: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let lines: Vec<&str> = output.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let header_title = if let Some(rest) = trimmed.strip_prefix("### Evidence [") {
            rest.find(']').map(|close| {
                let after = rest[close + 1..].trim();
                after
                    .strip_prefix('—')
                    .or_else(|| after.strip_prefix('-'))
                    .map(str::trim)
                    .unwrap_or(after)
                    .to_string()
            })
        } else if let Some(rest) = trimmed.strip_prefix('[') {
            rest.find(']').and_then(|close| {
                let inner = &rest[..close];
                let digits = inner.strip_prefix('S').unwrap_or(inner);
                if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                let title = rest[close + 1..].trim();
                (!title.is_empty()).then(|| title.to_string())
            })
        } else {
            None
        };
        let Some(title) = header_title else {
            i += 1;
            continue;
        };
        let fetched_default = trimmed.starts_with("### Evidence [");
        i += 1;
        let mut url = String::new();
        let mut source = String::new();
        let mut snippet = String::new();
        while i < lines.len() {
            let cur = lines[i].trim();
            if cur.starts_with("### Evidence [") || cur.starts_with("## ") || cur == "---" {
                break;
            }
            if cur.starts_with('[')
                && cur.find(']').is_some_and(|c| {
                    let inner = &cur[1..c];
                    let d = inner.strip_prefix('S').unwrap_or(inner);
                    !d.is_empty() && d.chars().all(|ch| ch.is_ascii_digit())
                })
            {
                break;
            }
            if let Some(u) = cur.strip_prefix("URL:") {
                if url.is_empty() {
                    url = u.trim().to_string();
                }
            } else if let Some(s) = cur.strip_prefix("Source:") {
                if source.is_empty() {
                    source = s.trim().to_string();
                }
            } else if let Some(s) = cur
                .strip_prefix("Summary:")
                .or_else(|| cur.strip_prefix("Snippet:"))
                .or_else(|| cur.strip_prefix("> "))
            {
                if snippet.is_empty() && !s.trim().is_empty() {
                    snippet = s.trim().to_string();
                }
            }
            i += 1;
        }
        if !url.is_empty() && seen_urls.insert(url.clone()) {
            let mut obj = Map::new();
            obj.insert("title".to_string(), Value::String(title));
            obj.insert("url".to_string(), Value::String(url));
            obj.insert("snippet".to_string(), Value::String(snippet));
            obj.insert("source".to_string(), Value::String(source));
            obj.insert("fetched".to_string(), Value::Bool(fetched_default));
            if let Some(row) = normalize_web_result_row(&obj, fetched_default) {
                rows.push(row);
            }
        }
    }
    rows
}

fn format_web_search_result(output: &str) -> ToolResultDisplay {
    let Ok(parsed) = serde_json::from_str::<Value>(output.trim()) else {
        let rows = parse_plain_web_search_rows(output);
        return ToolResultDisplay {
            query_override: None,
            results: (!rows.is_empty()).then_some(rows),
            extra_fields: Map::new(),
        };
    };
    let arr = match &parsed {
        Value::Array(a) => Some(a),
        Value::Object(o) => o
            .get("results")
            .or_else(|| o.get("items"))
            .and_then(Value::as_array),
        _ => None,
    };
    let Some(items) = arr else {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    };
    let rows: Vec<Value> = items
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|o| normalize_web_result_row(o, false))
        .collect();
    ToolResultDisplay {
        query_override: None,
        results: Some(rows),
        extra_fields: Map::new(),
    }
}

fn parse_plain_web_fetch_row(
    args: &Map<String, Value>,
    output: &str,
    default_fetched: bool,
) -> Option<Value> {
    let mut url = get_trimmed(args, "url");
    let mut title = String::new();
    let mut snippet = String::new();
    let mut in_body = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if !in_body {
            if trimmed.is_empty() {
                in_body = true;
                continue;
            }
            if let Some(u) = trimmed.strip_prefix("URL:") {
                if !u.trim().is_empty() {
                    url = u.trim().to_string();
                }
            } else if let Some(t) = trimmed.strip_prefix("Title:") {
                if !t.trim().is_empty() {
                    title = t.trim().to_string();
                }
            }
        } else if snippet.is_empty() && !trimmed.is_empty() {
            snippet = truncate_chars(trimmed, 240);
            break;
        }
    }
    if url.is_empty() {
        return None;
    }
    let mut obj = Map::new();
    obj.insert("url".to_string(), Value::String(url));
    if !title.is_empty() {
        obj.insert("title".to_string(), Value::String(title));
    }
    if !snippet.is_empty() {
        obj.insert("snippet".to_string(), Value::String(snippet));
    }
    obj.insert("source".to_string(), Value::String("web_fetch".to_string()));
    normalize_web_result_row(&obj, default_fetched)
}

fn format_web_fetch_result(
    args: &Map<String, Value>,
    output: &str,
    is_error: bool,
) -> ToolResultDisplay {
    let Ok(parsed) = serde_json::from_str::<Value>(output.trim()) else {
        let row = parse_plain_web_fetch_row(args, output, !is_error);
        return ToolResultDisplay {
            query_override: None,
            results: row.map(|r| vec![r]),
            extra_fields: Map::new(),
        };
    };
    let default_fetched = !is_error;
    let rows: Option<Vec<Value>> = match &parsed {
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|o| normalize_web_result_row(o, default_fetched))
                .collect(),
        ),
        Value::Object(obj) => {
            if let Some(items) = obj
                .get("results")
                .or_else(|| obj.get("items"))
                .and_then(Value::as_array)
            {
                Some(
                    items
                        .iter()
                        .filter_map(Value::as_object)
                        .filter_map(|o| normalize_web_result_row(o, default_fetched))
                        .collect(),
                )
            } else {
                let mut enriched = obj.clone();
                if !enriched.contains_key("url") {
                    let arg_url = get_trimmed(args, "url");
                    if !arg_url.is_empty() {
                        enriched.insert("url".to_string(), Value::String(arg_url));
                    }
                }
                normalize_web_result_row(&enriched, default_fetched).map(|row| vec![row])
            }
        }
        _ => None,
    };
    ToolResultDisplay {
        query_override: None,
        results: rows,
        extra_fields: Map::new(),
    }
}

// ── todo_write ───────────────────────────────────────────────────────────────

fn format_todo_write_result(
    args: &Map<String, Value>,
    output: &str,
    is_error: bool,
) -> ToolResultDisplay {
    let parsed_obj = serde_json::from_str::<Value>(output.trim())
        .ok()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        });

    let todos = parsed_obj
        .as_ref()
        .and_then(|o| {
            o.get("todos")
                .or_else(|| o.get("items"))
                .or_else(|| o.get("state").and_then(|s| s.get("todos")))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            args.get("todos")
                .or_else(|| args.get("items"))
                .and_then(Value::as_array)
        })
        .cloned();

    let Some(todos) = todos else {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    };

    let explanation = parsed_obj
        .as_ref()
        .and_then(|o| {
            o.get("todoExplanation")
                .or_else(|| o.get("explanation"))
                .or_else(|| o.get("state").and_then(|s| s.get("explanation")))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
        .unwrap_or_else(|| get_trimmed(args, "explanation"));

    let rejected = is_error
        || parsed_obj
            .as_ref()
            .is_some_and(|o| is_truthy(o.get("rejected").or_else(|| o.get("todoRejected"))));
    let no_op = parsed_obj
        .as_ref()
        .is_some_and(|o| is_truthy(o.get("no_op").or_else(|| o.get("todoNoop"))));
    let update_count = parsed_obj
        .as_ref()
        .and_then(|o| {
            as_int_like(
                o.get("todoUpdateCount")
                    .or_else(|| o.get("update_count"))
                    .or_else(|| o.get("state").and_then(|s| s.get("update_count"))),
            )
        })
        .unwrap_or(if rejected || no_op { 0 } else { 1 });

    let total = todos.len();
    let done = todos
        .iter()
        .filter(|t| t.get("status").and_then(Value::as_str) == Some("completed"))
        .count();
    let in_prog = todos
        .iter()
        .filter(|t| t.get("status").and_then(Value::as_str) == Some("in_progress"))
        .count();

    let badge = if rejected {
        "rejected".to_string()
    } else if no_op {
        "unchanged".to_string()
    } else if total > 0 {
        format!("{done}/{total}")
    } else {
        "cleared".to_string()
    };
    let title = if total > 0 {
        format!("Checklist · {done}/{total} done")
    } else {
        "Checklist cleared".to_string()
    };

    let mut meta = Map::new();
    meta.insert("todos".to_string(), Value::Array(todos));
    meta.insert("todoExplanation".to_string(), Value::String(explanation));
    meta.insert("todoRejected".to_string(), Value::Bool(rejected));
    meta.insert("todoNoop".to_string(), Value::Bool(no_op));
    meta.insert("todoUpdateCount".to_string(), json!(update_count));
    meta.insert("total".to_string(), json!(total));
    meta.insert("done".to_string(), json!(done));
    meta.insert("in_prog".to_string(), json!(in_prog));
    meta.insert("title".to_string(), Value::String(title));
    meta.insert("badge".to_string(), Value::String(badge));

    if let Some(ref obj) = parsed_obj {
        if let Some(reason) = obj.get("reason").and_then(Value::as_str) {
            meta.insert(
                "todoRejectReason".to_string(),
                Value::String(reason.to_string()),
            );
        }
        if let Some(board) = obj
            .get("coordinatorProgress")
            .or_else(|| {
                obj.get("publication")
                    .and_then(|p| p.get("coordinatorProgress"))
            })
            .filter(|v| is_truthy(Some(*v)))
        {
            meta.insert("coordinatorProgress".to_string(), board.clone());
        }
    }

    ToolResultDisplay {
        query_override: None,
        results: Some(vec![Value::Object(meta)]),
        extra_fields: Map::new(),
    }
}

// ── spawn_agents / spawn_subagent ────────────────────────────────────────────

fn format_spawn_agents_result(output: &str) -> ToolResultDisplay {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(output.trim()) else {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    };
    let run_id = obj
        .get("swarm_run_id")
        .or_else(|| obj.get("swarm_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let swarm_key = obj
        .get("swarm_key")
        .or_else(|| obj.get("swarmKey"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    // Native receipts name the roster `spawned`; legacy tool results name it `agents`.
    let agents = obj
        .get("agents")
        .or_else(|| obj.get("spawned"))
        .and_then(Value::as_array);
    if run_id.is_none() && swarm_key.is_none() && agents.is_none() {
        return ToolResultDisplay {
            query_override: None,
            results: None,
            extra_fields: Map::new(),
        };
    }

    let mut receipt = Map::new();
    if let Some(status) = obj.get("status").and_then(Value::as_str) {
        receipt.insert("status".to_string(), Value::String(status.to_string()));
    }
    let mut extra_fields = Map::new();
    extra_fields.insert("_swarm".to_string(), Value::Bool(true));
    if let Some(rid) = run_id {
        receipt.insert("swarm_run_id".to_string(), Value::String(rid.to_string()));
        extra_fields.insert("_swarmRunId".to_string(), Value::String(rid.to_string()));
    }
    if let Some(key) = swarm_key {
        receipt.insert("swarm_key".to_string(), Value::String(key.to_string()));
        extra_fields.insert("_swarmKey".to_string(), Value::String(key.to_string()));
    }
    if let Some(arr) = agents {
        let normalized: Vec<Value> = arr
            .iter()
            .map(|item| {
                let Some(mut map) = item.as_object().cloned() else {
                    return item.clone();
                };
                if !map.contains_key("id") {
                    if let Some(id) = map.get("agent_id").or_else(|| map.get("agentId")).cloned() {
                        map.insert("id".to_string(), id);
                    }
                }
                Value::Object(map)
            })
            .collect();
        receipt.insert("agents".to_string(), Value::Array(normalized.clone()));
        receipt.insert(
            "badge".to_string(),
            Value::String(format!("{} agents", normalized.len())),
        );
        extra_fields.insert("_swarmAgents".to_string(), Value::Array(normalized));
    }

    ToolResultDisplay {
        query_override: None,
        results: Some(vec![Value::Object(receipt)]),
        extra_fields,
    }
}

// ── browser_* ────────────────────────────────────────────────────────────────

fn format_browser_result(
    tool_name: &str,
    args: &Map<String, Value>,
    output: &str,
    is_error: bool,
) -> ToolResultDisplay {
    let empty = ToolResultDisplay {
        query_override: None,
        results: None,
        extra_fields: Map::new(),
    };
    let Ok(parsed) = serde_json::from_str::<Value>(output.trim()) else {
        if tool_name == "browser_execute_js" {
            return ToolResultDisplay {
                query_override: None,
                results: Some(vec![json!({
                    "badge": if is_error { "error" } else { "ok" },
                })]),
                extra_fields: Map::new(),
            };
        }
        return empty;
    };
    let Some(obj) = parsed.as_object() else {
        if tool_name == "browser_execute_js" {
            return ToolResultDisplay {
                query_override: None,
                results: Some(vec![json!({
                    "badge": if is_error { "error" } else { "ok" },
                })]),
                extra_fields: Map::new(),
            };
        }
        return empty;
    };

    let observed_title = obj
        .get("page")
        .and_then(|p| p.get("title"))
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 240));

    let query_override = observed_title.as_deref().and_then(|title| {
        let mut enriched = args.clone();
        enriched.insert("_tab_title".to_string(), Value::String(title.to_owned()));
        super::browser::format_browser_start(tool_name, &enriched)
    });

    if tool_name == "browser_execute_js" {
        let mut meta = Map::new();
        meta.insert(
            "badge".to_string(),
            Value::String(if is_error { "error" } else { "ok" }.to_string()),
        );
        if let Some(title) = observed_title {
            meta.insert("tabTitle".to_string(), Value::String(title));
        }
        return ToolResultDisplay {
            query_override,
            results: Some(vec![Value::Object(meta)]),
            extra_fields: Map::new(),
        };
    }

    ToolResultDisplay {
        query_override,
        results: None,
        extra_fields: Map::new(),
    }
}
