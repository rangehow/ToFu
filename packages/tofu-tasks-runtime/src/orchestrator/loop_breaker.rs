//! Pure-Rust tool-progress circuit breaker (`lib/tasks_pkg/orchestrator/_tool_loop_breaker.py`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::crypto::{py_json_dumps, sha256_hex};

pub const READ_TOOL: &str = "read_files";
pub const LINE_INFINITY: i64 = i64::MAX;
pub const MAX_TRACKED_READ_SOURCES: usize = 1024;
pub const MAX_PENDING_ARTIFACT_SCOPES: usize = 256;

const SHELL_TOOL_NAMES: &[&str] = &["run_command", "code_exec"];
const ARTIFACT_CONTINUATION_TOOLS: &[&str] = &["read_tool_artifact", "search_tool_artifact"];
const WINDOW_ARGUMENT_KEYS: &[&str] = &[
    "after",
    "before",
    "context_lines",
    "cursor",
    "end_line",
    "include_tool_details",
    "limit",
    "max_chars",
    "max_results",
    "offset",
    "page",
    "page_size",
    "raw",
    "start_line",
    "top_k",
];
const OBSERVATION_PROGRAMS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "find",
    "ls",
    "tree",
    "stat",
    "du",
    "df",
    "pwd",
    "cd",
    "echo",
    "printf",
    "jq",
    "tr",
    "cut",
    "comm",
    "column",
    "diff",
    "which",
    "type",
    "uname",
    "id",
    "ps",
    "printenv",
    "test",
    "[",
    "readlink",
    "realpath",
    "basename",
    "dirname",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "nproc",
    "free",
    "uptime",
    "lscpu",
    "od",
    "strings",
    "true",
    ":",
];
const GIT_OBSERVATION_SUBCOMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "grep",
    "ls-files",
    "ls-tree",
    "rev-parse",
    "rev-list",
    "describe",
    "shortlog",
    "cat-file",
    "name-rev",
];
const GIT_GLOBAL_VALUE_FLAGS: &[&str] = &["-C", "-c", "--git-dir", "--work-tree"];
const VISIBLE_ACTION_ORDER: &[&str] = &[
    "edit_file",
    "write_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
    "run_command",
];
const BUILTIN_FILE_WRITE_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
];
const READ_WARNING_REASONS: &[&str] = &["explicit_noop", "redundant_reads"];

fn exit_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[exit code: (-?\d+)\]\s*$").unwrap())
}

fn exit_code_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\Aexit_code=(-?\d+)\n").unwrap())
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").unwrap())
}

fn timestamp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?")
            .unwrap()
    })
}

fn env_assign_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap())
}

fn redir_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d*>>?\d?$").unwrap())
}

fn explicit_noop_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:(?:/usr/bin/|/bin/)?true|:|exit\s+0)\s*;?\s*(?:#.*)?$").unwrap()
    })
}

fn file_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^File:\s+.+?\s+\((?P<meta>[^)\n]+)\)(?P<suffix>[^\n]*)$").unwrap()
    })
}

fn range_meta_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^lines\s+(?P<start>\d+)-(?P<end>\d+)\s+of\s+\d+$").unwrap())
}

fn total_meta_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?P<total>\d+)\s+lines(?:,|$)").unwrap())
}

fn preview_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"showing first\s+(?P<shown>\d+)\s+lines").unwrap())
}

fn batch_write_receipt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|\n)(?:Applied|Inserted)\s+(?P<ok>\d+)/\d+\s+edits\b").unwrap()
    })
}

fn redir_dup_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d?>&\d").unwrap())
}

fn redir_amp_devnull_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"&>>?\s*/dev/null").unwrap())
}

fn redir_devnull_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d?>>?\s*/dev/null\b").unwrap())
}

fn whitespace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

// ── State Normalization & Reset ────────────────────────────────────────────

pub fn normalize_guard_state(raw: Option<&Value>) -> Map<String, Value> {
    let mut state = raw.and_then(Value::as_object).cloned().unwrap_or_default();
    state
        .entry("last_round_digest")
        .or_insert_with(|| Value::String(String::new()));
    state
        .entry("identical_repeat_count")
        .or_insert_with(|| json!(0));
    state
        .entry("exact_nudge_digest")
        .or_insert_with(|| Value::String(String::new()));
    state
        .entry("exact_remind_digest")
        .or_insert_with(|| Value::String(String::new()));
    state
        .entry("explicit_noop_rounds")
        .or_insert_with(|| Value::Array(Vec::new()));
    state
        .entry("semantic_nudge_count")
        .or_insert_with(|| json!(0));
    state
        .entry("redundant_read_streak")
        .or_insert_with(|| json!(0));
    state
        .entry("read_warning_round")
        .or_insert_with(|| json!(-1));
    state
        .entry("read_sources")
        .or_insert_with(|| Value::Object(Map::new()));
    state
        .entry("last_round_messages")
        .or_insert_with(|| Value::Array(Vec::new()));
    state
        .entry("pending_artifacts_by_scope")
        .or_insert_with(|| Value::Object(Map::new()));
    state
        .entry("fail_fp")
        .or_insert_with(|| Value::String(String::new()));
    state.entry("fail_fp_rounds").or_insert_with(|| json!(0));
    state
        .entry("fail_fp_nudged")
        .or_insert_with(|| Value::Bool(false));
    state
        .entry("fail_fp_after_nudge")
        .or_insert_with(|| json!(0));
    state
        .entry("poll_sig")
        .or_insert_with(|| Value::String(String::new()));
    state.entry("poll_streak").or_insert_with(|| json!(0));
    state
        .entry("poll_nudged")
        .or_insert_with(|| Value::Bool(false));
    state.entry("poll_after_nudge").or_insert_with(|| json!(0));

    for key in ["read_sources", "pending_artifacts_by_scope"] {
        if !state.get(key).is_some_and(Value::is_object) {
            state.insert(key.into(), Value::Object(Map::new()));
        }
    }
    if let Some(rs) = state.get("read_sources").and_then(Value::as_object) {
        if !rs.values().all(Value::is_object) {
            let filtered: Map<String, Value> = rs
                .iter()
                .filter(|(_, v)| v.is_object())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            state.insert("read_sources".into(), Value::Object(filtered));
        }
    }
    if !state
        .get("last_round_messages")
        .is_some_and(Value::is_array)
    {
        state.insert("last_round_messages".into(), Value::Array(Vec::new()));
    }
    if !state
        .get("explicit_noop_rounds")
        .is_some_and(Value::is_array)
    {
        state.insert("explicit_noop_rounds".into(), Value::Array(Vec::new()));
    }
    if !state
        .get("read_warning_round")
        .is_some_and(|v| v.as_i64().is_some())
    {
        state.insert("read_warning_round".into(), json!(-1));
    }
    state
}

fn end_redundant_read_stretch(state: &mut Map<String, Value>) {
    state.insert("redundant_read_streak".into(), json!(0));
    state.insert("read_warning_round".into(), json!(-1));
}

fn forget_read_coverage(state: &mut Map<String, Value>) {
    end_redundant_read_stretch(state);
    if let Some(sources) = state.get_mut("read_sources").and_then(Value::as_object_mut) {
        for source in sources.values_mut() {
            if let Some(obj) = source.as_object_mut() {
                obj.insert("spans".into(), Value::Array(Vec::new()));
            }
        }
    }
    state.insert(
        "pending_artifacts_by_scope".into(),
        Value::Object(Map::new()),
    );
}

fn reset_semantic_episode(state: &mut Map<String, Value>) {
    state.insert("explicit_noop_rounds".into(), Value::Array(Vec::new()));
    state.insert("semantic_nudge_count".into(), json!(0));
    end_redundant_read_stretch(state);
    state.insert("read_sources".into(), Value::Object(Map::new()));
    state.insert(
        "pending_artifacts_by_scope".into(),
        Value::Object(Map::new()),
    );
}

pub fn reset_guard(raw_state: Option<&Value>) -> Value {
    let mut state = normalize_guard_state(raw_state);
    let mut had_chain = state
        .get("identical_repeat_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0
        || !state
            .get("last_round_digest")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        || state
            .get("redundant_read_streak")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            != 0
        || state
            .get("read_warning_round")
            .and_then(Value::as_i64)
            .unwrap_or(-1)
            >= 0;
    state.insert("identical_repeat_count".into(), json!(0));
    state.insert("last_round_digest".into(), Value::String(String::new()));
    state.insert("exact_nudge_digest".into(), Value::String(String::new()));
    state.insert("exact_remind_digest".into(), Value::String(String::new()));
    end_redundant_read_stretch(&mut state);
    if let Some(pending) = state
        .get_mut("pending_artifacts_by_scope")
        .and_then(Value::as_object_mut)
    {
        for obs in pending.values_mut() {
            if let Some(obj) = obs.as_object_mut() {
                if obj.remove("warnedRound").is_some() {
                    had_chain = true;
                }
            }
        }
    }
    json!({
        "state": Value::Object(state),
        "had_chain": had_chain,
    })
}

// ── Row Helpers & Hashing ──────────────────────────────────────────────────

fn parse_args(row: &Map<String, Value>) -> Map<String, Value> {
    match row.get("toolArgs") {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

fn canonical_args(row: &Map<String, Value>) -> String {
    match row.get("toolArgs") {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) => {
                if parsed.is_null() {
                    "{}".into()
                } else {
                    py_json_dumps(&parsed, true, true, false)
                }
            }
            Err(_) => s.clone(),
        },
        Some(v) if !v.is_null() => py_json_dumps(v, true, true, false),
        _ => "{}".into(),
    }
}

fn outcome_text(row: &Map<String, Value>) -> String {
    if let Some(content) = row.get("toolContent").filter(|v| !v.is_null()) {
        return match content {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    }
    let results = row
        .get("results")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    py_json_dumps(&results, true, false, false)
}

fn row_v2_envelope(row: &Map<String, Value>) -> Option<&Map<String, Value>> {
    row.get("_v2_envelope").and_then(Value::as_object)
}

pub fn round_loop_digest(rows: &[Value]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut buf: Vec<u8> = Vec::new();
    for r in rows {
        let Some(row) = r.as_object() else {
            continue;
        };
        buf.extend_from_slice(
            row.get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .as_bytes(),
        );
        buf.push(0);
        buf.extend_from_slice(canonical_args(row).as_bytes());
        buf.push(0);
        buf.extend_from_slice(
            row.get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .as_bytes(),
        );
        buf.push(0);
        buf.extend_from_slice(outcome_text(row).as_bytes());
        buf.push(1);
    }
    sha256_hex(&buf)
}

pub fn first_repeated_call_label(rows: &[Value]) -> String {
    let Some(first) = rows.first().and_then(Value::as_object) else {
        return "?".into();
    };
    let name = first
        .get("toolName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let args = canonical_args(first);
    let args_trunc: String = args.chars().take(120).collect();
    format!("{name}({args_trunc})")
}

// ── Shell Command Observation Classifier ───────────────────────────────────

fn has_output_redirection(command: &str) -> bool {
    let s1 = redir_dup_re().replace_all(command, "");
    let s2 = redir_amp_devnull_re().replace_all(&s1, "");
    let s3 = redir_devnull_re().replace_all(&s2, "");
    let bytes = s3.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'>' {
            let prev = if i > 0 { bytes[i - 1] } else { 0 };
            if !matches!(prev, b'<' | b'>' | b'&' | b'|') {
                return true;
            }
        }
    }
    false
}

/// POSIX shlex matching Python's `shlex.shlex(text, posix=True, punctuation_chars='|&;')`
/// with `whitespace_split=True`.
fn posix_shlex_split(text: &str) -> Result<Vec<String>, ()> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                match chars.next() {
                    Some(next @ ('"' | '\\' | '$' | '`' | '\n')) => {
                        if next != '\n' {
                            current.push(next);
                        }
                    }
                    Some(other) => {
                        current.push('\\');
                        current.push(other);
                    }
                    None => return Err(()),
                }
            } else {
                current.push(ch);
            }
            continue;
        }
        // Unquoted state
        if ch == '#' && !has_token {
            // Comment to end of line
            break;
        }
        if ch.is_whitespace() {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
            continue;
        }
        if matches!(ch, '|' | '&' | ';') {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
            let mut punct = String::new();
            punct.push(ch);
            while let Some(&next) = chars.peek() {
                if matches!(next, '|' | '&' | ';') {
                    punct.push(chars.next().unwrap());
                } else {
                    break;
                }
            }
            tokens.push(punct);
            continue;
        }
        if ch == '\'' {
            in_single = true;
            has_token = true;
            continue;
        }
        if ch == '"' {
            in_double = true;
            has_token = true;
            continue;
        }
        if ch == '\\' {
            match chars.next() {
                Some(escaped) => {
                    current.push(escaped);
                    has_token = true;
                }
                None => return Err(()),
            }
            continue;
        }
        current.push(ch);
        has_token = true;
    }
    if in_single || in_double {
        return Err(());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

fn segment_program(segment: &[String]) -> Option<&str> {
    for token in segment {
        if env_assign_re().is_match(token) {
            continue;
        }
        if redir_token_re().is_match(token) {
            continue;
        }
        let base = token.rsplit('/').next().unwrap_or("");
        return if base.is_empty() { None } else { Some(base) };
    }
    None
}

fn git_subcommand(segment: &[String]) -> &str {
    let mut seen_program = false;
    let mut skip_next = false;
    for token in segment {
        if !seen_program {
            if token.rsplit('/').next() == Some("git") {
                seen_program = true;
            }
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if GIT_GLOBAL_VALUE_FLAGS.contains(&token.as_str()) {
            skip_next = true;
            continue;
        }
        if token.starts_with('-') {
            continue;
        }
        return token.as_str();
    }
    ""
}

pub fn shell_command_is_observation(command: &str) -> bool {
    let text = command.trim();
    if text.is_empty() {
        return false;
    }
    if explicit_noop_re().is_match(text) {
        return true;
    }
    if text
        .chars()
        .any(|c| matches!(c, '$' | '`' | '(' | ')' | '\n' | '\r'))
    {
        return false;
    }
    if has_output_redirection(text) {
        return false;
    }
    let Ok(tokens) = posix_shlex_split(text) else {
        return false;
    };
    let mut segments: Vec<Vec<String>> = vec![Vec::new()];
    for tok in tokens {
        if !tok.is_empty() && tok.chars().all(|c| matches!(c, '|' | '&' | ';')) {
            segments.push(Vec::new());
        } else {
            segments.last_mut().unwrap().push(tok);
        }
    }
    let mut saw_program = false;
    for seg in &segments {
        if seg.iter().any(|t| env_assign_re().is_match(t)) {
            return false;
        }
        let Some(prog) = segment_program(seg) else {
            continue;
        };
        saw_program = true;
        let rest = if seg.len() > 1 { &seg[1..] } else { &[] };
        if prog == "find"
            && rest.iter().any(|t| {
                ["-exec", "-ok", "-delete", "-fls", "-fprint", "-fprintf"]
                    .iter()
                    .any(|p| t.starts_with(p))
            })
        {
            return false;
        }
        if prog == "rg"
            && rest
                .iter()
                .any(|t| t.starts_with("--pre") || t.starts_with("--hostname-bin"))
        {
            return false;
        }
        if prog == "tree" && rest.iter().any(|t| t.starts_with("-o")) {
            return false;
        }
        if rest.iter().any(|t| t.starts_with("--output")) {
            return false;
        }
        if OBSERVATION_PROGRAMS.contains(&prog) {
            continue;
        }
        if prog == "git" {
            if rest.iter().any(|t| {
                [
                    "-c",
                    "-O",
                    "--config-env",
                    "--exec-path",
                    "--ext-diff",
                    "--textconv",
                    "--open-files-in-pager",
                    "--paginate",
                ]
                .iter()
                .any(|p| t.starts_with(p))
            }) {
                return false;
            }
            if GIT_OBSERVATION_SUBCOMMANDS.contains(&git_subcommand(seg)) {
                continue;
            }
            return false;
        }
        return false;
    }
    saw_program
}

// ── Row Classification, Exit Codes & Fingerprints ──────────────────────────

fn shell_command_argument<'a>(
    shell_cmd_args: &'a HashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    if let Some(arg) = shell_cmd_args.get(name) {
        if !arg.is_empty() {
            return Some(arg.as_str());
        }
    }
    if SHELL_TOOL_NAMES.contains(&name) {
        Some("command")
    } else {
        None
    }
}

fn is_explicit_noop_row(
    row: &Map<String, Value>,
    shell_cmd_args: &HashMap<String, String>,
) -> bool {
    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    let Some(arg_name) = shell_command_argument(shell_cmd_args, name) else {
        return false;
    };
    let args = parse_args(row);
    args.get(arg_name)
        .and_then(Value::as_str)
        .is_some_and(|cmd| explicit_noop_re().is_match(cmd.trim()))
}

fn row_failed(row: &Map<String, Value>) -> bool {
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if matches!(
        status.as_str(),
        "error" | "rejected" | "aborted" | "timeout" | "failed"
    ) {
        return true;
    }
    let env = row_v2_envelope(row);
    if env.is_some_and(|e| e.get("status").and_then(Value::as_str) == Some("error")) {
        return true;
    }
    let content = match env {
        Some(e) => e
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        None => outcome_text(row),
    };
    let low = content.trim_start().to_lowercase();
    [
        "error:",
        "rejected:",
        "timed out",
        "file not found:",
        "file too large",
        "error reading ",
    ]
    .iter()
    .any(|p| low.starts_with(p))
}

fn write_result_meta_verdict(row: &Map<String, Value>) -> Option<bool> {
    let mut saw_verdict = false;
    if let Some(results) = row.get("results").and_then(Value::as_array) {
        for r in results {
            let Some(obj) = r.as_object() else {
                continue;
            };
            if let Some(Value::Bool(ok)) = obj.get("writeOk") {
                saw_verdict = true;
                if *ok {
                    return Some(true);
                }
            }
            if let Some(Value::Array(summaries)) = obj.get("editSummaries") {
                saw_verdict = true;
                if summaries.iter().any(|s| {
                    s.as_object()
                        .and_then(|o| o.get("status"))
                        .and_then(Value::as_str)
                        == Some("ok")
                }) {
                    return Some(true);
                }
            }
        }
    }
    if saw_verdict {
        Some(false)
    } else {
        None
    }
}

fn row_has_confirmed_write(row: &Map<String, Value>) -> bool {
    if row_failed(row) {
        return false;
    }
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if !status.is_empty() && status != "done" {
        return false;
    }
    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    if !BUILTIN_FILE_WRITE_TOOLS.contains(&name) {
        return true;
    }
    if let Some(verdict) = write_result_meta_verdict(row) {
        return verdict;
    }
    let content = outcome_text(row);
    let trimmed = content.trim_start();
    if let Some(caps) = batch_write_receipt_re().captures(trimmed) {
        if let Some(ok_m) = caps.name("ok") {
            return ok_m.as_str().parse::<i64>().unwrap_or(0) > 0;
        }
    }
    let low = trimmed.to_lowercase();
    match name {
        "write_file" => low.starts_with("file created:") || low.starts_with("file updated:"),
        "apply_diff" => low.starts_with("applied diff to "),
        "insert_content" => low.starts_with("inserted "),
        _ => false,
    }
}

pub fn round_action_kind(
    rows: &[Value],
    write_tools: &HashSet<&str>,
    shell_cmd_args: &HashMap<String, String>,
) -> &'static str {
    let mut saw_opaque = false;
    for r in rows {
        let Some(row) = r.as_object() else {
            continue;
        };
        let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
        if is_explicit_noop_row(row, shell_cmd_args) {
            continue;
        }
        if let Some(cmd_arg) = shell_command_argument(shell_cmd_args, name) {
            let args = parse_args(row);
            let is_obs = args
                .get(cmd_arg)
                .and_then(Value::as_str)
                .is_some_and(shell_command_is_observation);
            if !is_obs {
                saw_opaque = true;
            }
            continue;
        }
        if write_tools.contains(name) {
            if row_has_confirmed_write(row) {
                return "confirmed_write";
            }
            saw_opaque = true;
        }
    }
    if saw_opaque {
        "opaque_action"
    } else {
        ""
    }
}

pub fn classify_round_rows(
    rows: &[Value],
    write_tools: &HashSet<&str>,
    readonly_tools: &HashSet<&str>,
    shell_cmd_args: &HashMap<String, String>,
) -> Vec<&'static str> {
    let mut kinds = Vec::with_capacity(rows.len());
    for r in rows {
        let Some(row) = r.as_object() else {
            kinds.push("neutral");
            continue;
        };
        let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
        if let Some(cmd_arg) = shell_command_argument(shell_cmd_args, name) {
            if is_explicit_noop_row(row, shell_cmd_args) {
                kinds.push("shell_obs");
                continue;
            }
            let args = parse_args(row);
            let is_obs = args
                .get(cmd_arg)
                .and_then(Value::as_str)
                .is_some_and(shell_command_is_observation);
            kinds.push(if is_obs { "shell_obs" } else { "shell_opaque" });
            continue;
        }
        if write_tools.contains(name) && row_has_confirmed_write(row) {
            kinds.push("mutation");
            continue;
        }
        if readonly_tools.contains(name) {
            kinds.push("observation");
            continue;
        }
        kinds.push("neutral");
    }
    kinds
}

pub fn shell_exit_code(row: &Map<String, Value>) -> Option<i64> {
    let mut candidates: Vec<String> = Vec::with_capacity(2);
    if let Some(env) = row_v2_envelope(row) {
        candidates.push(
            env.get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
    }
    candidates.push(outcome_text(row));
    for text in &candidates {
        if let Some(caps) = exit_code_re()
            .captures(text)
            .or_else(|| exit_code_prefix_re().captures(text))
        {
            if let Ok(code) = caps[1].parse::<i64>() {
                return Some(code);
            }
        }
    }
    None
}

fn tail_chars(s: &str, max_chars: usize) -> &str {
    let count = s.chars().count();
    if count <= max_chars {
        return s;
    }
    let skip = count - max_chars;
    let byte_idx = s.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(0);
    &s[byte_idx..]
}

pub fn failure_fingerprint(row: &Map<String, Value>) -> String {
    let mut text = row_v2_envelope(row)
        .and_then(|e| e.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if text.is_empty() {
        text = outcome_text(row);
    }
    let exit_code = exit_code_re()
        .captures(&text)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| "?".into());
    let tail800 = tail_chars(&text, 800);
    let no_ansi = ansi_re().replace_all(tail800, "");
    let no_ts = timestamp_re().replace_all(&no_ansi, "<TS>");
    let collapsed = whitespace_re().replace_all(&no_ts, " ");
    let norm = collapsed.trim().to_lowercase();
    let norm_tail = tail_chars(&norm, 400);
    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    let cargs = canonical_args(row);
    let raw = format!("{name}\x00{cargs}\x00{exit_code}\x00{norm_tail}");
    sha256_hex(raw.as_bytes())[..16].to_string()
}

// ── Read Coverage & Visibility Binding ─────────────────────────────────────

fn line_number(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(default).max(1),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(default).max(1),
        _ => default,
    }
}

fn read_specs(row: &Map<String, Value>) -> Vec<(String, i64, i64)> {
    let args = parse_args(row);
    let raw_list: Vec<Value> = match args.get("reads").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => {
            if args
                .get("path")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
            {
                vec![Value::Object(args)]
            } else {
                Vec::new()
            }
        }
    };
    let mut specs = Vec::new();
    for raw in raw_list {
        let obj = match raw {
            Value::String(s) => {
                let mut m = Map::new();
                m.insert("path".into(), Value::String(s));
                m
            }
            Value::Object(m) => m,
            _ => continue,
        };
        let mut path = obj
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if path.is_empty() {
            continue;
        }
        while let Some(rest) = path.strip_prefix("./") {
            path = rest.to_string();
        }
        let mut start = line_number(obj.get("start_line"), 1);
        let mut end = line_number(obj.get("end_line"), LINE_INFINITY);
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        specs.push((path, start, end));
    }
    specs
}

fn returned_read_bounds(text: &str) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    for caps in file_header_re().captures_iter(text) {
        let meta = caps.name("meta").map(|m| m.as_str().trim()).unwrap_or("");
        if let Some(rm) = range_meta_re().captures(meta) {
            let s = rm["start"].parse::<i64>().unwrap_or(1);
            let e = rm["end"].parse::<i64>().unwrap_or(1);
            out.push((s, e));
            continue;
        }
        if let Some(tm) = total_meta_re().captures(meta) {
            let suffix = caps.name("suffix").map(|m| m.as_str()).unwrap_or("");
            let end = preview_suffix_re()
                .captures(suffix)
                .and_then(|pm| pm["shown"].parse::<i64>().ok())
                .unwrap_or_else(|| tm["total"].parse::<i64>().unwrap_or(1));
            out.push((1, end.max(1)));
        }
    }
    out
}

fn effective_read_specs(
    row: &Map<String, Value>,
    requested: Vec<(String, i64, i64)>,
) -> Vec<(String, i64, i64)> {
    let text = if let Some(env) = row_v2_envelope(row) {
        if let Some(items) = env.get("items").and_then(Value::as_array) {
            if !items.is_empty() {
                let mut proven = Vec::new();
                for (req_spec, item_v) in requested.iter().zip(items.iter()) {
                    let Some(item) = item_v.as_object() else {
                        continue;
                    };
                    if item.get("type").and_then(Value::as_str) != Some("file_read/v1")
                        || item.get("status").and_then(Value::as_str) != Some("ok")
                        || item
                            .get("previewTruncated")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        continue;
                    }
                    let preview = item.get("preview").and_then(Value::as_str).unwrap_or("");
                    let ret = returned_read_bounds(preview);
                    let (s, e) = if ret.len() == 1 {
                        ret[0]
                    } else {
                        (req_spec.1, req_spec.2)
                    };
                    proven.push((req_spec.0.clone(), s, e));
                }
                return proven;
            }
        }
        if env.get("status").and_then(Value::as_str) == Some("partial")
            || env
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return Vec::new();
        }
        env.get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        outcome_text(row)
    };
    let returned = returned_read_bounds(&text);
    if returned.len() != requested.len() {
        return requested;
    }
    requested
        .into_iter()
        .zip(returned)
        .map(|((path, _, _), (rs, re))| (path, rs, re))
        .collect()
}

fn add_read_coverage(
    coverage: &mut HashMap<String, Vec<[i64; 2]>>,
    path: &str,
    start: i64,
    end: i64,
) {
    let existing = coverage.get(path).cloned().unwrap_or_default();
    let mut merged: Vec<[i64; 2]> = Vec::with_capacity(existing.len() + 1);
    let mut next_left = start;
    let mut next_right = end;
    for [left, right] in existing {
        if right.saturating_add(1) < next_left {
            merged.push([left, right]);
        } else if next_right.saturating_add(1) < left {
            merged.push([next_left, next_right]);
            next_left = left;
            next_right = right;
        } else {
            next_left = next_left.min(left);
            next_right = next_right.max(right);
        }
    }
    merged.push([next_left, next_right]);
    coverage.insert(path.to_string(), merged);
}

pub fn live_read_coverage(state: &Map<String, Value>) -> HashMap<String, Vec<[i64; 2]>> {
    let mut coverage: HashMap<String, Vec<[i64; 2]>> = HashMap::new();
    if let Some(sources) = state.get("read_sources").and_then(Value::as_object) {
        for src in sources.values() {
            if let Some(spans) = src.get("spans").and_then(Value::as_array) {
                for span in spans {
                    if let Some(arr) = span.as_array() {
                        if arr.len() == 3 {
                            if let (Some(p), Some(s), Some(e)) =
                                (arr[0].as_str(), arr[1].as_i64(), arr[2].as_i64())
                            {
                                add_read_coverage(&mut coverage, p, s, e);
                            }
                        }
                    }
                }
            }
        }
    }
    coverage
}

pub fn live_evidence_ids(state: &Map<String, Value>) -> Vec<String> {
    let mut ids: HashSet<String> = HashSet::new();
    if let Some(sources) = state.get("read_sources").and_then(Value::as_object) {
        for src in sources.values() {
            if let Some(ev) = src.get("evidence").and_then(Value::as_str) {
                if !ev.is_empty() {
                    ids.insert(ev.to_string());
                }
            }
        }
    }
    let mut out: Vec<String> = ids.into_iter().collect();
    out.sort();
    out
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| {
                let o = b.as_object()?;
                if o.get("type").and_then(Value::as_str) == Some("text") {
                    Some(o.get("text").and_then(Value::as_str).unwrap_or(""))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn content_shape(content: &Value) -> i64 {
    match content {
        Value::String(s) => s.chars().count() as i64,
        Value::Array(blocks) => {
            let mut size = blocks.len() as i64;
            for b in blocks {
                if let Some(obj) = b.as_object() {
                    size += obj
                        .get("text")
                        .and_then(Value::as_str)
                        .map(|s| s.chars().count())
                        .unwrap_or(0) as i64;
                    if let Some(img) = obj.get("image_url").and_then(Value::as_object) {
                        size += img
                            .get("url")
                            .and_then(Value::as_str)
                            .map(|s| s.chars().count())
                            .unwrap_or(0) as i64;
                    }
                }
            }
            size
        }
        _ => -1,
    }
}

fn content_digest(content: &Value) -> String {
    match content {
        Value::String(s) => sha256_hex(s.as_bytes()),
        other => {
            let payload = py_json_dumps(other, true, false, false);
            sha256_hex(payload.as_bytes())
        }
    }
}

fn row_message_id(
    row: &Map<String, Value>,
    visible: Option<&Map<String, Value>>,
) -> Option<String> {
    let mut call_ids: Vec<&str> = Vec::new();
    for key in ["toolCallId", "parentToolCallId"] {
        if let Some(s) = row.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                call_ids.push(s);
            }
        }
    }
    let Some(vis) = visible else {
        return Some(String::new());
    };
    if call_ids.is_empty() {
        return Some(String::new());
    }
    call_ids
        .into_iter()
        .find(|cid| vis.contains_key(*cid))
        .map(str::to_string)
}

fn still_visible(
    visible: &Map<String, Value>,
    call_id: &str,
    shape: Option<i64>,
    digest: &str,
    exact: bool,
) -> bool {
    let Some(content) = visible.get(call_id) else {
        return false;
    };
    if Some(content_shape(content)) != shape {
        return false;
    }
    !exact || content_digest(content) == digest
}

fn previous_round_still_visible(
    state: &Map<String, Value>,
    visible: Option<&Map<String, Value>>,
) -> bool {
    let Some(vis) = visible else {
        return true;
    };
    if let Some(entries) = state.get("last_round_messages").and_then(Value::as_array) {
        for entry in entries {
            if let Some(arr) = entry.as_array() {
                if arr.len() == 3 {
                    let cid = arr[0].as_str().unwrap_or("");
                    let shape = arr[1].as_i64();
                    let digest = arr[2].as_str().unwrap_or("");
                    if !still_visible(vis, cid, shape, digest, true) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

struct ReadObs {
    key: String,
    message_id: Option<String>,
    request: String,
    outcome: String,
    evidence: String,
    failed: bool,
    specs: Vec<(String, i64, i64)>,
    seen: bool,
}

fn read_observation(row: &Map<String, Value>, visible: Option<&Map<String, Value>>) -> ReadObs {
    let outcome_txt = outcome_text(row);
    let env = row_v2_envelope(row);
    let failed = row_failed(row);
    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    let specs = if !failed && name == READ_TOOL {
        effective_read_specs(row, read_specs(row))
    } else {
        Vec::new()
    };
    let mut args_str = canonical_args(row);
    if SHELL_TOOL_NAMES.contains(&name) {
        let mut parsed = parse_args(row);
        if parsed.remove("description").is_some() {
            args_str = py_json_dumps(&Value::Object(parsed), true, true, false);
        }
    }
    let message_id = row_message_id(row, visible);
    let seen = match (&message_id, visible) {
        (Some(mid), _) if mid.is_empty() => true,
        (Some(mid), Some(vis)) => vis
            .get(mid)
            .is_some_and(|c| message_text(c).contains(&outcome_txt)),
        _ => false,
    };
    let key = row
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let lr = row
                .get("llmRound")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "None".into());
            let rn = row
                .get("roundNum")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "None".into());
            format!("row:{lr}:{rn}")
        });
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    let request = sha256_hex(format!("{name}\x00{args_str}").as_bytes());
    let outcome = sha256_hex(format!("{status}\x00{outcome_txt}").as_bytes());
    let evidence = env
        .and_then(|e| {
            e.get("evidenceId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    e.get("artifactRef")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
        })
        .unwrap_or("")
        .to_string();
    ReadObs {
        key,
        message_id,
        request,
        outcome,
        evidence,
        failed,
        specs,
        seen,
    }
}

fn observations_add_evidence(obs_list: &[ReadObs], state: &Map<String, Value>) -> bool {
    let live_sources: Vec<&Map<String, Value>> = state
        .get("read_sources")
        .and_then(Value::as_object)
        .map(|m| m.values().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let coverage = live_read_coverage(state);
    let evidence_ids: HashSet<String> = live_evidence_ids(state).into_iter().collect();

    for obs in obs_list {
        if !obs.seen {
            return true;
        }
        let same_req: Vec<&Map<String, Value>> = live_sources
            .iter()
            .copied()
            .filter(|s| s.get("request").and_then(Value::as_str) == Some(obs.request.as_str()))
            .collect();
        let prev_outcome = same_req
            .last()
            .and_then(|s| s.get("outcome"))
            .and_then(Value::as_str);
        if obs.failed || obs.specs.is_empty() {
            if !obs.evidence.is_empty() {
                if !evidence_ids.contains(&obs.evidence) {
                    return true;
                }
                continue;
            }
            if prev_outcome != Some(obs.outcome.as_str()) {
                return true;
            }
            continue;
        }
        if let Some(po) = prev_outcome {
            if po != obs.outcome.as_str() {
                return true;
            }
        }
        if same_req
            .iter()
            .any(|s| s.get("outcome").and_then(Value::as_str) == Some(obs.outcome.as_str()))
        {
            continue;
        }
        let any_new_span = obs.specs.iter().any(|(path, start, end)| {
            !coverage
                .get(path)
                .is_some_and(|spans| spans.iter().any(|[l, r]| *l <= *start && *r >= *end))
        });
        if any_new_span {
            return true;
        }
    }
    false
}

fn prune_hidden_read_sources<F>(
    state: &mut Map<String, Value>,
    visible: Option<&Map<String, Value>>,
    needs_exact: Option<F>,
) -> usize
where
    F: Fn(&Map<String, Value>) -> bool,
{
    let Some(vis) = visible else {
        return 0;
    };
    let Some(sources) = state.get_mut("read_sources").and_then(Value::as_object_mut) else {
        return 0;
    };
    let mut verdicts: HashMap<(String, bool), bool> = HashMap::new();
    let mut to_remove: Vec<String> = Vec::new();
    for (key, src_v) in sources.iter() {
        let Some(src) = src_v.as_object() else {
            continue;
        };
        let call_id = src.get("callId").and_then(Value::as_str).unwrap_or("");
        if call_id.is_empty() {
            continue;
        }
        let exact = needs_exact.as_ref().is_some_and(|f| f(src));
        let vk = (call_id.to_string(), exact);
        let ok = *verdicts.entry(vk).or_insert_with(|| {
            still_visible(
                vis,
                call_id,
                src.get("shape").and_then(Value::as_i64),
                src.get("digest").and_then(Value::as_str).unwrap_or(""),
                exact,
            )
        });
        if !ok {
            to_remove.push(key.clone());
        }
    }
    let removed = to_remove.len();
    for k in to_remove {
        sources.shift_remove(&k);
    }
    removed
}

fn record_read_sources(
    state: &mut Map<String, Value>,
    observations: &[ReadObs],
    identities: &HashMap<String, (i64, String)>,
    max_tracked: usize,
) {
    let sources = state
        .entry("read_sources")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .unwrap();
    for obs in observations {
        if !obs.seen {
            continue;
        }
        let mid = obs.message_id.as_deref().unwrap_or("");
        let (shape_val, digest_str) = match identities.get(mid) {
            Some((sh, dg)) => (json!(sh), dg.clone()),
            None => (Value::Null, String::new()),
        };
        sources.shift_remove(&obs.key);
        while sources.len() >= max_tracked {
            if let Some(first_key) = sources.keys().next().cloned() {
                sources.shift_remove(&first_key);
            } else {
                break;
            }
        }
        let spans: Vec<Value> = obs.specs.iter().map(|(p, s, e)| json!([p, s, e])).collect();
        sources.insert(
            obs.key.clone(),
            json!({
                "callId": mid,
                "shape": shape_val,
                "digest": digest_str,
                "request": obs.request,
                "outcome": obs.outcome,
                "evidence": obs.evidence,
                "spans": spans,
            }),
        );
    }
}

// ── Visible Actions & Nudges ───────────────────────────────────────────────

pub fn visible_action_tools(catalog: &[Value]) -> Vec<String> {
    let mut names: HashSet<String> = HashSet::new();
    for tool in catalog {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let fn_name = obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
        if let Some(n) = fn_name {
            names.insert(n.to_string());
        }
    }
    VISIBLE_ACTION_ORDER
        .iter()
        .filter(|&&n| names.contains(n))
        .map(|&n| n.to_string())
        .collect()
}

pub fn nudge_text(visible_actions: &[String], reason: &str) -> String {
    let action_hint = if !visible_actions.is_empty() {
        format!(
            "either issue the real next action ({}), inspect genuinely new evidence, or finish now and report your findings",
            visible_actions.join(", ")
        )
    } else {
        "finish now and report your findings, or inspect genuinely new evidence with the read-only tools available to you".into()
    };
    if reason == "exact_repetition" {
        return "[SYSTEM: IDENTICAL TOOL LOOP DETECTED]\nThe same tool call has now returned the exact same outcome four rounds in a row. No new visible evidence has been observed from these repetitions.\n\nChange strategy now: inspect genuinely new evidence, use different arguments or another available tool, or finish now and report your findings. Do not issue the identical call again; one more identical round will be stopped by the harness.".into();
    }
    if reason == "unresolved_artifact" {
        return "[SYSTEM: UNCONSUMED TOOL-RESULT ARTIFACT]\nA large read returned a partial ToolResultEnvelopeV2 with an artifactRef, but subsequent calls kept re-reading the same resource with different window arguments while returning the same model-visible projection. Those calls have not exposed the evidence omitted from the prior envelope.\n\nContinue the latest result now with read_tool_artifact (artifact_ref=<artifactRef>, cursor=<cursor>) or search_tool_artifact, or rerun the source with a genuinely narrower query that returns an untruncated result. Do not page the same partial source again without consuming or replacing its recovery handle; one more unresolved retry will be stopped.".into();
    }
    let observation = if reason == "explicit_noop" {
        "The previous shell tool executed only an explicit no-op (`true`, `:`, or `exit 0`), so it changed no state and returned no evidence."
    } else {
        "The recent read-only calls repeat evidence already returned and still visible in your context, with no new result or intervening state change. Alternating tools or changing a description does not add evidence."
    };
    format!(
        "[SYSTEM: TOOL ROUND MADE NO SEMANTIC PROGRESS]\n{observation}\n\nDo not issue placeholder tools or re-read covered evidence merely to obtain another model round. Continue reasoning in this response, then {action_hint}. A further no-progress tool round will be stopped by the harness."
    )
}

// ── Stagnation Detectors ───────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn update_stagnation_detectors(
    state: &mut Map<String, Value>,
    rows: &[Value],
    write_tools: &HashSet<&str>,
    readonly_tools: &HashSet<&str>,
    shell_cmd_args: &HashMap<String, String>,
    fail_nudge: i64,
    fail_grace: i64,
    poll_nudge: i64,
    poll_grace: i64,
    previous_round_visible: bool,
) -> Option<(&'static str, &'static str)> {
    if rows.is_empty() {
        return None;
    }
    let kinds = classify_round_rows(rows, write_tools, readonly_tools, shell_cmd_args);
    let has_mutation = kinds.contains(&"mutation");
    let opaque_rows: Vec<&Map<String, Value>> = rows
        .iter()
        .zip(kinds.iter())
        .filter(|(_, &k)| k == "shell_opaque")
        .filter_map(|(r, _)| r.as_object())
        .collect();
    let failing: Vec<&Map<String, Value>> = opaque_rows
        .iter()
        .copied()
        .filter(|row| shell_exit_code(row).is_some_and(|c| c != 0))
        .collect();

    if rows.len() == 1 && failing.len() == 1 {
        let fp = failure_fingerprint(failing[0]);
        let prev_fp = state.get("fail_fp").and_then(Value::as_str).unwrap_or("");
        if fp != prev_fp || !previous_round_visible {
            state.insert("fail_fp".into(), Value::String(fp));
            state.insert("fail_fp_rounds".into(), json!(1));
            state.insert("fail_fp_nudged".into(), Value::Bool(false));
            state.insert("fail_fp_after_nudge".into(), json!(0));
        } else {
            let next_r = state
                .get("fail_fp_rounds")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            state.insert("fail_fp_rounds".into(), json!(next_r));
            if state
                .get("fail_fp_nudged")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let next_a = state
                    .get("fail_fp_after_nudge")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    + 1;
                state.insert("fail_fp_after_nudge".into(), json!(next_a));
            }
        }
    } else {
        state.insert("fail_fp".into(), Value::String(String::new()));
        state.insert("fail_fp_rounds".into(), json!(0));
        state.insert("fail_fp_nudged".into(), Value::Bool(false));
        state.insert("fail_fp_after_nudge".into(), json!(0));
    }

    let mut poll_sig = String::new();
    if !has_mutation
        && !kinds.contains(&"neutral")
        && !opaque_rows.is_empty()
        && failing.is_empty()
        && opaque_rows.iter().all(|r| shell_exit_code(r) == Some(0))
        && !rows.iter().filter_map(Value::as_object).any(row_failed)
    {
        let full = round_loop_digest(rows);
        poll_sig = full.chars().take(16).collect();
    }

    let prev_poll = state.get("poll_sig").and_then(Value::as_str).unwrap_or("");
    if !poll_sig.is_empty() && poll_sig == prev_poll && previous_round_visible {
        let next_s = state
            .get("poll_streak")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        state.insert("poll_streak".into(), json!(next_s));
        if state
            .get("poll_nudged")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let next_a = state
                .get("poll_after_nudge")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            state.insert("poll_after_nudge".into(), json!(next_a));
        }
    } else if !poll_sig.is_empty() {
        state.insert("poll_sig".into(), Value::String(poll_sig));
        state.insert("poll_streak".into(), json!(1));
        state.insert("poll_nudged".into(), Value::Bool(false));
        state.insert("poll_after_nudge".into(), json!(0));
    } else {
        state.insert("poll_sig".into(), Value::String(String::new()));
        state.insert("poll_streak".into(), json!(0));
        state.insert("poll_nudged".into(), Value::Bool(false));
        state.insert("poll_after_nudge".into(), json!(0));
    }

    let fail_fp_nonempty = !state
        .get("fail_fp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty();
    let fail_nudged = state
        .get("fail_fp_nudged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fail_rounds = state
        .get("fail_fp_rounds")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let fail_after = state
        .get("fail_fp_after_nudge")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if fail_fp_nonempty && !fail_nudged && fail_rounds >= fail_nudge {
        return Some(("fail_fp", "nudge"));
    }
    if fail_nudged && fail_after >= fail_grace {
        return Some(("fail_fp", "stop"));
    }

    let poll_sig_nonempty = !state
        .get("poll_sig")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty();
    let poll_nudged = state
        .get("poll_nudged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let poll_streak = state
        .get("poll_streak")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let poll_after = state
        .get("poll_after_nudge")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if poll_sig_nonempty && !poll_nudged && poll_streak >= poll_nudge {
        return Some(("poll", "nudge"));
    }
    if poll_nudged && poll_after >= poll_grace {
        return Some(("poll", "stop"));
    }
    None
}

// ── Unresolved Artifact Retries ────────────────────────────────────────────

fn without_windows(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if !WINDOW_ARGUMENT_KEYS.contains(&k.to_lowercase().as_str()) {
                    out.insert(k.clone(), without_windows(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(without_windows).collect()),
        other => other.clone(),
    }
}

fn artifact_resource_scope(row: &Map<String, Value>) -> String {
    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
    let resource = without_windows(&Value::Object(parse_args(row)));
    let payload = py_json_dumps(
        &json!({ "tool": name, "resource": resource }),
        true,
        true,
        false,
    );
    sha256_hex(payload.as_bytes())
}

fn artifact_ref_from_row(row: &Map<String, Value>) -> String {
    let Some(env) = row_v2_envelope(row) else {
        return String::new();
    };
    if env.get("status").and_then(Value::as_str) != Some("partial") {
        return String::new();
    }
    env.get("artifactRef")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn partial_visible_digest(row: &Map<String, Value>) -> String {
    let Some(env) = row_v2_envelope(row) else {
        return String::new();
    };
    let visible = json!({
        "status": env.get("status").cloned().unwrap_or(Value::Null),
        "summary": env.get("summary").cloned().unwrap_or(Value::Null),
        "items": env.get("items").cloned().unwrap_or(Value::Null),
        "error": env.get("error").cloned().unwrap_or(Value::Null),
    });
    let payload = py_json_dumps(&visible, true, true, false);
    sha256_hex(payload.as_bytes())
}

fn bounded_count(v: Option<&Value>, maximum: i64) -> i64 {
    v.and_then(Value::as_i64).unwrap_or(0).clamp(0, maximum)
}

// ── Raw Task Slice Extractors ──────────────────────────────────────────────

fn is_superseded_round(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.get("_providerAttemptDiscarded") == Some(&Value::Bool(true)) {
        return true;
    }
    let Some(first) = obj
        .get("results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
    else {
        return false;
    };
    if first.get("badge").and_then(Value::as_str) != Some("superseded") {
        return false;
    }
    let has_fetched_chars = first
        .get("fetchedChars")
        .and_then(Value::as_f64)
        .is_some_and(|n| n > 0.0);
    let has_real_result = obj.get("toolContent").is_some_and(|v| !v.is_null())
        || first.get("fetched") == Some(&Value::Bool(true))
        || has_fetched_chars;
    !has_real_result
}

fn env_int_from_map(env: &Map<String, Value>, name: &str, default: i64, minimum: i64) -> i64 {
    let raw = env
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return default;
    }
    match raw.parse::<i64>() {
        Ok(v) => v.max(minimum),
        Err(_) => default,
    }
}

// ── Full Unified Round Evaluation ──────────────────────────────────────────

pub fn evaluate_round(payload: &Value) -> Value {
    let mut state = normalize_guard_state(payload.get("state"));
    let round_num = payload
        .get("round_num")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let derived_rows: Vec<Value>;
    let rows: &[Value] = if let Some(arr) = payload.get("rows").and_then(Value::as_array) {
        arr.as_slice()
    } else if let Some(tr) = payload.get("tool_rounds").and_then(Value::as_array) {
        let mut filtered: Vec<Value> = tr
            .iter()
            .filter(|r| {
                r.as_object()
                    .and_then(|o| o.get("llmRound"))
                    .and_then(Value::as_i64)
                    == Some(round_num)
                    && !is_superseded_round(r)
            })
            .cloned()
            .collect();
        filtered.sort_by_key(|r| {
            r.as_object()
                .and_then(|o| o.get("roundNum"))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        });
        derived_rows = filtered;
        derived_rows.as_slice()
    } else {
        &[]
    };

    let derived_visible: Map<String, Value>;
    let visible: Option<&Map<String, Value>> =
        if let Some(vis) = payload.get("visible_messages").and_then(Value::as_object) {
            Some(vis)
        } else if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
            let mut m = Map::new();
            for msg in msgs {
                if let Some(obj) = msg.as_object() {
                    if obj.get("role").and_then(Value::as_str) == Some("tool") {
                        if let Some(cid) = obj
                            .get("tool_call_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            m.insert(
                                cid.to_string(),
                                obj.get("content").cloned().unwrap_or(Value::Null),
                            );
                        }
                    }
                }
            }
            derived_visible = m;
            Some(&derived_visible)
        } else {
            None
        };
    let has_messages = visible.is_some();

    let empty_env = Map::new();
    let env_map = payload
        .get("env")
        .and_then(Value::as_object)
        .unwrap_or(&empty_env);

    let max_consecutive_identical = payload
        .get("max_consecutive_identical")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let max_explicit_noop_rounds = payload
        .get("max_explicit_noop_rounds")
        .and_then(Value::as_i64)
        .unwrap_or(2) as usize;
    let max_redundant_read_rounds = payload
        .get("max_redundant_read_rounds")
        .and_then(Value::as_i64)
        .unwrap_or(3);
    let max_unresolved_artifact_retries = payload
        .get("max_unresolved_artifact_retries")
        .and_then(Value::as_i64)
        .unwrap_or(2);
    let exact_remind_threshold = payload
        .get("exact_remind_threshold")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            let env_rem = env_int_from_map(env_map, "TOFU_LOOP_EXACT_REMIND", 2, 1);
            1.max(env_rem.min(max_consecutive_identical - 1))
        });
    let extended_enabled = payload
        .get("extended_enabled")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            let raw = env_map
                .get("TOFU_LOOP_EXTENDED")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_else(|| "1".to_string());
            !matches!(raw.as_str(), "0" | "false" | "no" | "off")
        });
    let max_tracked = payload
        .get("max_tracked_read_sources")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(MAX_TRACKED_READ_SOURCES);

    let write_tools: HashSet<&str> = payload
        .get("write_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let readonly_tools: HashSet<&str> = payload
        .get("readonly_tools")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let shell_cmd_args: HashMap<String, String> =
        if let Some(m) = payload.get("shell_command_args").and_then(Value::as_object) {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        } else if let Some(docs) = payload.get("contract_docs").and_then(Value::as_object) {
            docs.iter()
                .filter_map(|(name, doc)| {
                    let arg = doc
                        .as_object()?
                        .get("shellCommandArgument")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())?;
                    Some((name.clone(), arg.to_string()))
                })
                .collect()
        } else {
            HashMap::new()
        };
    let visible_actions: Vec<String> = if let Some(a) = payload
        .get("visible_action_tools")
        .and_then(Value::as_array)
    {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    } else if let Some(cat) = payload.get("tool_catalog").and_then(Value::as_array) {
        visible_action_tools(cat)
    } else {
        Vec::new()
    };

    let empty_thresh = Map::new();
    let thresh = payload
        .get("thresholds")
        .and_then(Value::as_object)
        .unwrap_or(&empty_thresh);
    let fail_nudge = thresh
        .get("fail_nudge")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| env_int_from_map(env_map, "TOFU_LOOP_FAIL_NUDGE", 4, 1));
    let fail_grace = thresh
        .get("fail_grace")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| env_int_from_map(env_map, "TOFU_LOOP_FAIL_GRACE", 2, 1));
    let poll_nudge = thresh
        .get("poll_nudge")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| env_int_from_map(env_map, "TOFU_LOOP_POLL_NUDGE", 4, 1));
    let poll_grace = thresh
        .get("poll_grace")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| env_int_from_map(env_map, "TOFU_LOOP_POLL_GRACE", 2, 1));

    let prior_corrections = state
        .get("semantic_nudge_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let prev_round_visible = previous_round_still_visible(&state, visible);

    // Compute round message identities
    let mut identities: HashMap<String, (i64, String)> = HashMap::new();
    let mut last_round_msgs: Vec<Value> = Vec::new();
    for r in rows {
        if let Some(row) = r.as_object() {
            if let Some(cid) = row_message_id(row, visible) {
                if !cid.is_empty() && !identities.contains_key(&cid) {
                    if let Some(content) = visible.and_then(|v| v.get(&cid)) {
                        let sh = content_shape(content);
                        let dg = content_digest(content);
                        last_round_msgs.push(json!([cid, sh, dg]));
                        identities.insert(cid, (sh, dg));
                    }
                }
            }
        }
    }
    state.insert("last_round_messages".into(), Value::Array(last_round_msgs));

    let mut actions: Vec<Value> = Vec::new();
    let mut corrected_this_round = false;

    let push_semantic_nudge =
        |state: &mut Map<String, Value>, actions: &mut Vec<Value>, reason: &str| {
            let prompt = nudge_text(&visible_actions, reason);
            let next_cnt = state
                .get("semantic_nudge_count")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            state.insert("semantic_nudge_count".into(), json!(next_cnt));
            if READ_WARNING_REASONS.contains(&reason) {
                state.insert("read_warning_round".into(), json!(round_num));
            }
            actions.push(json!({
                "kind": "semantic_nudge",
                "reason": reason,
                "prompt": prompt,
            }));
        };

    // ── 1. Exact Repetition ──
    let digest = round_loop_digest(rows);
    let last_digest = state
        .get("last_round_digest")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if digest.is_empty() || digest != last_digest || !prev_round_visible {
        state.insert("identical_repeat_count".into(), json!(0));
        state.insert("last_round_digest".into(), Value::String(digest));
        state.insert("exact_nudge_digest".into(), Value::String(String::new()));
        state.insert("exact_remind_digest".into(), Value::String(String::new()));
    } else {
        let repeats = state
            .get("identical_repeat_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            + 1;
        state.insert("identical_repeat_count".into(), json!(repeats));
        let repeated_label = first_repeated_call_label(rows);
        if has_messages
            && repeats >= exact_remind_threshold
            && repeats < max_consecutive_identical
            && state.get("exact_remind_digest").and_then(Value::as_str) != Some(digest.as_str())
        {
            state.insert("exact_remind_digest".into(), Value::String(digest.clone()));
            let prompt = format!(
                "[SYSTEM: The last {} tool rounds issued the exact same call ({repeated_label}) and got the same outcome every time. Repeating it again will not produce new information — use the results you already have, change the approach, or state the concrete blocker instead of re-issuing the identical call.]",
                repeats + 1
            );
            actions.push(json!({
                "kind": "repeat_reminder",
                "prompt": prompt,
                "repeats": repeats,
                "repeated": repeated_label,
            }));
        }
        if repeats >= max_consecutive_identical {
            if has_messages
                && state.get("exact_nudge_digest").and_then(Value::as_str) != Some(digest.as_str())
            {
                state.insert("exact_nudge_digest".into(), Value::String(digest));
                push_semantic_nudge(&mut state, &mut actions, "exact_repetition");
                corrected_this_round = true;
            } else {
                actions.push(json!({
                    "kind": "force_stop",
                    "reason": format!("consecutive_identical_rounds_{repeats}"),
                    "detail": format!(
                        "The model repeated the exact same tool call {} times in a row and every repetition returned the same result. The task was stopped instead of spending more requests. Repeated call: {repeated_label}",
                        repeats + 1
                    ),
                    "raw": format!("consecutive_identical_rounds={repeats}"),
                }));
                return json!({
                    "state": Value::Object(state),
                    "stop": true,
                    "actions": actions,
                    "visible_action_tools": visible_actions,
                });
            }
        }
    }

    // ── 2. Semantic Stall ──
    let mut semantic_stopped = false;
    if rows.is_empty() {
        end_redundant_read_stretch(&mut state);
    } else {
        let action_kind = round_action_kind(rows, &write_tools, &shell_cmd_args);
        if action_kind == "confirmed_write" {
            reset_semantic_episode(&mut state);
        } else if action_kind == "opaque_action" {
            forget_read_coverage(&mut state);
        } else {
            // 2a. Unresolved artifact retries
            let mut artifact_stopped = false;
            {
                let consumed_refs: HashSet<String> = rows
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|r| {
                        ARTIFACT_CONTINUATION_TOOLS
                            .contains(&r.get("toolName").and_then(Value::as_str).unwrap_or(""))
                    })
                    .filter_map(|r| {
                        parse_args(r)
                            .get("artifact_ref")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .collect();
                let pending = state
                    .entry("pending_artifacts_by_scope")
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .unwrap();
                let remove_consumed: Vec<String> = pending
                    .iter()
                    .filter(|(_, v)| {
                        v.get("artifactRef")
                            .and_then(Value::as_str)
                            .is_some_and(|ar| consumed_refs.contains(ar))
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in remove_consumed {
                    pending.remove(&k);
                }

                let source_rows: Vec<(&Map<String, Value>, String)> = rows
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|r| {
                        let n = r.get("toolName").and_then(Value::as_str).unwrap_or("");
                        readonly_tools.contains(n) && !ARTIFACT_CONTINUATION_TOOLS.contains(&n)
                    })
                    .map(|r| (r, artifact_resource_scope(r)))
                    .collect();

                if let Some(vis) = visible {
                    let touched: HashSet<&str> =
                        source_rows.iter().map(|(_, sc)| sc.as_str()).collect();
                    let remove_hidden: Vec<String> = pending
                        .iter()
                        .filter(|(sc, v)| {
                            let cid = v.get("callId").and_then(Value::as_str).unwrap_or("");
                            !cid.is_empty()
                                && !still_visible(
                                    vis,
                                    cid,
                                    v.get("shape").and_then(Value::as_i64),
                                    v.get("digest").and_then(Value::as_str).unwrap_or(""),
                                    touched.contains(sc.as_str()),
                                )
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in remove_hidden {
                        pending.remove(&k);
                    }
                }

                let prior_pending = pending.clone();
                let mut retries: Map<String, Value> = Map::new();
                for (row, scope) in &source_rows {
                    let name = row.get("toolName").and_then(Value::as_str).unwrap_or("");
                    let previous = prior_pending.get(scope).and_then(Value::as_object);
                    let artifact_ref = artifact_ref_from_row(row);
                    let visible_digest = partial_visible_digest(row);
                    let same_vis = previous.is_some_and(|p| {
                        !visible_digest.is_empty()
                            && visible_digest.as_str()
                                == p.get("visibleDigest").and_then(Value::as_str).unwrap_or("")
                    });
                    if let Some(prev) = previous {
                        if row_failed(row) || (!artifact_ref.is_empty() && same_vis) {
                            retries.insert(scope.clone(), Value::Object(prev.clone()));
                        } else if artifact_ref.is_empty() {
                            pending.remove(scope);
                            continue;
                        }
                    }
                    if !artifact_ref.is_empty() {
                        let mid_opt = row_message_id(row, visible);
                        let Some(mid) = mid_opt else {
                            pending.remove(scope);
                            retries.remove(scope);
                            continue;
                        };
                        let max_b = (max_unresolved_artifact_retries + 1).max(1);
                        let mut retry_cnt = if same_vis {
                            bounded_count(previous.and_then(|p| p.get("retryCount")), max_b)
                        } else {
                            0
                        };
                        if retries.contains_key(scope) {
                            retry_cnt += 1;
                        }
                        if !pending.contains_key(scope)
                            && pending.len() >= MAX_PENDING_ARTIFACT_SCOPES
                        {
                            if let Some(fk) = pending.keys().next().cloned() {
                                pending.shift_remove(&fk);
                            }
                        }
                        let mut entry = Map::new();
                        entry.insert("artifactRef".into(), Value::String(artifact_ref));
                        entry.insert("toolName".into(), Value::String(name.to_string()));
                        entry.insert("retryCount".into(), json!(retry_cnt));
                        entry.insert("round".into(), json!(round_num));
                        entry.insert("visibleDigest".into(), Value::String(visible_digest));
                        if !mid.is_empty() {
                            let (sh_v, dg_s) = match identities.get(&mid) {
                                Some((sh, dg)) => (json!(sh), dg.clone()),
                                None => (Value::Null, String::new()),
                            };
                            entry.insert("callId".into(), Value::String(mid));
                            entry.insert("shape".into(), sh_v);
                            entry.insert("digest".into(), Value::String(dg_s));
                        }
                        if same_vis {
                            if let Some(wr) = previous
                                .and_then(|p| p.get("warnedRound"))
                                .and_then(Value::as_i64)
                            {
                                entry.insert("warnedRound".into(), json!(wr));
                            }
                        }
                        let ev = Value::Object(entry);
                        pending.insert(scope.clone(), ev.clone());
                        if retries.contains_key(scope) {
                            retries.insert(scope.clone(), ev);
                        }
                    } else if let Some(prev) = previous {
                        if retries.contains_key(scope) {
                            let mut updated = prev.clone();
                            let max_b = (max_unresolved_artifact_retries + 1).max(1);
                            let next_rc = bounded_count(prev.get("retryCount"), max_b) + 1;
                            updated.insert("retryCount".into(), json!(next_rc));
                            let uv = Value::Object(updated);
                            pending.insert(scope.clone(), uv.clone());
                            retries.insert(scope.clone(), uv);
                        }
                    }
                }

                if !retries.is_empty() {
                    let worst_scope = retries
                        .iter()
                        .max_by_key(|(_, v)| {
                            v.get("retryCount").and_then(Value::as_i64).unwrap_or(0)
                        })
                        .map(|(k, _)| k.clone())
                        .unwrap();
                    let retry_cnt = retries[&worst_scope]
                        .get("retryCount")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let warned_round = retries[&worst_scope]
                        .get("warnedRound")
                        .and_then(Value::as_i64);
                    if retry_cnt >= max_unresolved_artifact_retries.max(1) && !corrected_this_round
                    {
                        if !warned_round.is_some_and(|wr| wr < round_num) {
                            push_semantic_nudge(&mut state, &mut actions, "unresolved_artifact");
                            corrected_this_round = true;
                            if let Some(wobj) = state
                                .get_mut("pending_artifacts_by_scope")
                                .and_then(Value::as_object_mut)
                                .and_then(|m| m.get_mut(&worst_scope))
                                .and_then(Value::as_object_mut)
                            {
                                wobj.insert("warnedRound".into(), json!(round_num));
                            }
                        } else {
                            let nudges = state
                                .get("semantic_nudge_count")
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            let scope16: String = worst_scope.chars().take(16).collect();
                            actions.push(json!({
                                "kind": "force_stop",
                                "reason": "semantic_unresolved_artifact_loop",
                                "detail": "The model repeatedly re-read the same resource after partial results supplied recoverable artifactRef cursors, but the model-visible projection did not advance, including after a corrective instruction. It neither consumed the artifact nor obtained new visible evidence, so the task was stopped instead of spending more requests.",
                                "raw": format!("unresolved_artifact_retries={retry_cnt};scope={scope16};nudges={nudges}"),
                            }));
                            artifact_stopped = true;
                        }
                    }
                }
            }
            if artifact_stopped {
                semantic_stopped = true;
            } else if rows
                .iter()
                .filter_map(Value::as_object)
                .any(|r| is_explicit_noop_row(r, &shell_cmd_args))
            {
                // 2b. Explicit noop
                let noop_rounds = state
                    .entry("explicit_noop_rounds")
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                    .unwrap();
                noop_rounds.push(json!(round_num));
                let noop_len = noop_rounds.len();
                let noop_repr =
                    py_json_dumps(&Value::Array(noop_rounds.clone()), false, false, false);
                if !corrected_this_round {
                    if noop_len >= max_explicit_noop_rounds || prior_corrections >= 1 {
                        let nudges = state
                            .get("semantic_nudge_count")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        actions.push(json!({
                            "kind": "force_stop",
                            "reason": "semantic_noop_tool_loop",
                            "detail": "The model used an explicit shell no-op as a placeholder after the harness had already instructed it to perform a substantive action, inspect new evidence, or finish. The task was stopped to prevent a sacrificial-tool loop.",
                            "raw": format!("explicit_noop_rounds={noop_repr};nudges={nudges}"),
                        }));
                        semantic_stopped = true;
                    } else {
                        push_semantic_nudge(&mut state, &mut actions, "explicit_noop");
                        corrected_this_round = true;
                    }
                }
            } else {
                // 2c. Redundant read-only rounds
                let kinds =
                    classify_round_rows(rows, &write_tools, &readonly_tools, &shell_cmd_args);
                let is_read_only = rows.iter().zip(kinds.iter()).all(|(r, &k)| {
                    matches!(k, "observation" | "shell_obs")
                        && r.as_object()
                            .and_then(|o| o.get("status"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("done")
                            == "done"
                });
                if !is_read_only {
                    forget_read_coverage(&mut state);
                } else {
                    let obs_list: Vec<ReadObs> = rows
                        .iter()
                        .filter_map(Value::as_object)
                        .map(|r| read_observation(r, visible))
                        .collect();
                    let _dropped = prune_hidden_read_sources::<fn(&Map<String, Value>) -> bool>(
                        &mut state, visible, None,
                    );
                    let mut added = observations_add_evidence(&obs_list, &state);
                    if !added && visible.is_some() {
                        let paths: HashSet<&str> = obs_list
                            .iter()
                            .flat_map(|o| o.specs.iter().map(|(p, _, _)| p.as_str()))
                            .collect();
                        let reqs: HashSet<&str> =
                            obs_list.iter().map(|o| o.request.as_str()).collect();
                        let evs: HashSet<&str> = obs_list
                            .iter()
                            .filter(|o| !o.evidence.is_empty())
                            .map(|o| o.evidence.as_str())
                            .collect();
                        let exact_dropped = prune_hidden_read_sources(
                            &mut state,
                            visible,
                            Some(|src: &Map<String, Value>| {
                                src.get("request")
                                    .and_then(Value::as_str)
                                    .is_some_and(|r| reqs.contains(r))
                                    || src
                                        .get("evidence")
                                        .and_then(Value::as_str)
                                        .is_some_and(|e| evs.contains(e))
                                    || src.get("spans").and_then(Value::as_array).is_some_and(
                                        |sp| {
                                            sp.iter().any(|s| {
                                                s.as_array()
                                                    .and_then(|a| a.first())
                                                    .and_then(Value::as_str)
                                                    .is_some_and(|p| paths.contains(p))
                                            })
                                        },
                                    )
                            }),
                        );
                        if exact_dropped > 0 {
                            added = observations_add_evidence(&obs_list, &state);
                        }
                    }
                    record_read_sources(&mut state, &obs_list, &identities, max_tracked);
                    if added {
                        end_redundant_read_stretch(&mut state);
                    } else {
                        let streak = state
                            .get("redundant_read_streak")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            + 1;
                        state.insert("redundant_read_streak".into(), json!(streak));
                        if streak >= max_redundant_read_rounds && !corrected_this_round {
                            let warned_round = state
                                .get("read_warning_round")
                                .and_then(Value::as_i64)
                                .unwrap_or(-1);
                            if !(0 <= warned_round && warned_round < round_num) {
                                push_semantic_nudge(&mut state, &mut actions, "redundant_reads");
                                corrected_this_round = true;
                            } else {
                                let nudges = state
                                    .get("semantic_nudge_count")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                actions.push(json!({
                                    "kind": "force_stop",
                                    "reason": "semantic_redundant_read_loop",
                                    "detail": "The model kept repeating read-only operations whose earlier results were still visible in its context, after a corrective instruction and with no new evidence or state change since. The task was stopped instead of spending more requests.",
                                    "raw": format!(
                                        "redundant_read_streak={streak};warned_round={};nudges={nudges}",
                                        warned_round + 1
                                    ),
                                }));
                                semantic_stopped = true;
                            }
                        }
                    }
                }
            }
        }
    }

    if semantic_stopped {
        return json!({
            "state": Value::Object(state),
            "stop": true,
            "actions": actions,
            "visible_action_tools": visible_actions,
        });
    }

    // ── 3. Extended Stagnation Detectors ──
    if extended_enabled {
        let pending = update_stagnation_detectors(
            &mut state,
            rows,
            &write_tools,
            &readonly_tools,
            &shell_cmd_args,
            fail_nudge,
            fail_grace,
            poll_nudge,
            poll_grace,
            prev_round_visible,
        );
        if !corrected_this_round {
            if let Some((detector, mut kind)) = pending {
                if kind == "nudge" && !has_messages {
                    kind = "stop";
                }
                if detector == "fail_fp" {
                    let fp = state.get("fail_fp").and_then(Value::as_str).unwrap_or("");
                    let rounds_n = state
                        .get("fail_fp_rounds")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let sig = format!("fp={fp} rounds={rounds_n}");
                    if kind == "nudge" {
                        state.insert("fail_fp_nudged".into(), Value::Bool(true));
                        state.insert("fail_fp_after_nudge".into(), json!(0));
                        let prompt = format!(
                            "[SYSTEM: PERSISTENT IDENTICAL FAILURE DETECTED]\nThe same command has now failed {rounds_n} times with the same error, and the attempts in between have not changed the error output. Repeating this fix-and-rerun cycle is not converging.\n\nStop retrying the same approach. Step back and form a fundamentally different hypothesis: re-read the complete error, inspect the code path or configuration it names, verify one assumption with a small probe, or finish now and report the concrete blocker. {fail_grace} more identical failure(s) will be stopped by the harness."
                        );
                        actions.push(json!({
                            "kind": "stagnation_nudge",
                            "detector": "persistent_identical_failure",
                            "prompt": prompt,
                            "signature": sig,
                        }));
                    } else {
                        actions.push(json!({
                            "kind": "audit_stagnation",
                            "detector": "persistent_identical_failure",
                            "action": "stop",
                            "signature": sig,
                        }));
                        actions.push(json!({
                            "kind": "force_stop",
                            "reason": "semantic_persistent_failure_loop",
                            "detail": "The same command kept failing with the identical error across repeated attempts, including after a corrective instruction to change approach. The cycle was not converging, so the task was stopped instead of spending more requests.",
                            "raw": format!("persistent_failure {sig}"),
                        }));
                        return json!({
                            "state": Value::Object(state),
                            "stop": true,
                            "actions": actions,
                            "visible_action_tools": visible_actions,
                        });
                    }
                } else if detector == "poll" {
                    let psig = state.get("poll_sig").and_then(Value::as_str).unwrap_or("");
                    let streak = state
                        .get("poll_streak")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let sig = format!("sig={psig} streak={streak}");
                    if kind == "nudge" {
                        state.insert("poll_nudged".into(), Value::Bool(true));
                        state.insert("poll_after_nudge".into(), json!(0));
                        let prompt = format!(
                            "[SYSTEM: REPEATED IDENTICAL VERIFICATION DETECTED]\nThe same command(s) have now succeeded {streak} times in a row with no intervening observed state change or new visible output. Further identical checks may not advance the goal.\n\nProceed now: either take the next substantive action toward the actual goal, or finish and summarize what was verified. Do not poll the same check again; {poll_grace} more identical re-run(s) will stop this turn as incomplete; you can Continue afterward."
                        );
                        actions.push(json!({
                            "kind": "stagnation_nudge",
                            "detector": "success_poll",
                            "prompt": prompt,
                            "signature": sig,
                        }));
                    } else {
                        actions.push(json!({
                            "kind": "force_incomplete_stop",
                            "reason": "success_poll_incomplete",
                            "detail": "The same verification command(s) succeeded repeatedly with no intervening change, including after an instruction to proceed or finish. The turn was stopped as incomplete, not as proof that the goal was achieved. Use Continue to resume.",
                            "signature": sig,
                        }));
                        return json!({
                            "state": Value::Object(state),
                            "stop": true,
                            "actions": actions,
                            "visible_action_tools": visible_actions,
                        });
                    }
                }
            }
        }
    }

    json!({
        "state": Value::Object(state),
        "stop": false,
        "actions": actions,
        "visible_action_tools": visible_actions,
    })
}
