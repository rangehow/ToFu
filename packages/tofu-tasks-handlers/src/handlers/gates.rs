use crate::error::RpcResult;
use crate::llm_fallback::canonical_json_string;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn format_commas_usize(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

pub fn collect_target_paths(fn_args: &Value) -> Vec<String> {
    let Some(map) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    if let Some(edits) = map.get("edits").and_then(Value::as_array) {
        for e in edits {
            if let Some(p) = e
                .as_object()
                .and_then(|o| o.get("path"))
                .and_then(Value::as_str)
            {
                let trimmed = p.trim();
                if !trimmed.is_empty() {
                    paths.push(trimmed.to_string());
                }
            }
        }
    }
    if let Some(p) = map.get("path").and_then(Value::as_str) {
        let trimmed = p.trim();
        if !trimmed.is_empty() && !paths.iter().any(|existing| existing == trimmed) {
            paths.push(trimmed.to_string());
        }
    }
    paths
}

pub fn read_target_paths(args: &Value) -> Vec<String> {
    let Some(map) = args.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(reads) = map.get("reads").and_then(Value::as_array) {
        for spec in reads {
            let p = match spec {
                Value::Object(o) => o.get("path").and_then(Value::as_str),
                Value::String(s) => Some(s.as_str()),
                _ => None,
            };
            if let Some(raw) = p {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
            }
        }
    } else if let Some(raw) = map.get("path").and_then(Value::as_str) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn covered_read_paths(fn_args: &Value) -> Vec<String> {
    let Some(map) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut raws = Vec::new();
    if let Some(reads) = map.get("reads").and_then(Value::as_array) {
        for spec in reads {
            if let Some(obj) = spec.as_object() {
                if let Some(p) = obj.get("path").filter(|v| value_is_truthy(v)) {
                    let s = match p {
                        Value::String(st) => st.trim().to_string(),
                        other => other.to_string().trim().to_string(),
                    };
                    if !s.is_empty() {
                        raws.push(s);
                    }
                }
            } else if let Some(s) = spec.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    raws.push(trimmed.to_string());
                }
            }
        }
    }
    if let Some(p) = map.get("path").and_then(Value::as_str) {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            raws.push(trimmed.to_string());
        }
    }
    raws
}

pub fn result_indicates_success(name: &str, result_text: &str) -> bool {
    if result_text.trim().is_empty() {
        return false;
    }
    let s = result_text.trim_start();
    if name == "read_files" {
        static READ_ERR_RE: OnceLock<Regex> = OnceLock::new();
        static READ_HDR_RE: OnceLock<Regex> = OnceLock::new();
        let err_re = READ_ERR_RE.get_or_init(|| {
            Regex::new(
                r"(?im)^(?:\[\d+\]\s*)?(?:Error\b|File not found\b|\[Binary file:|\[Unverified file read:)",
            )
            .unwrap()
        });
        if err_re.is_match(s) {
            return false;
        }
        let hdr_re = READ_HDR_RE.get_or_init(|| Regex::new(r"^=== .+ ===(?:\n|$)").unwrap());
        return s.starts_with("File: ") || hdr_re.is_match(s);
    }
    if name == "write_file" {
        return [
            "File created",
            "File written",
            "File updated",
            "File appended",
            "Wrote ",
            "Appended ",
        ]
        .iter()
        .any(|prefix| s.starts_with(prefix));
    }
    static EDIT_OK_RE: OnceLock<Regex> = OnceLock::new();
    let edit_re = EDIT_OK_RE.get_or_init(|| {
        Regex::new(r"^(?:Applied|Inserted)\s+(?:[1-9]\d*/\d+\s|diff\b|content\b)").unwrap()
    });
    edit_re.is_match(s)
}

pub fn successful_paths(name: &str, args: &Value, result_text: &str) -> Vec<String> {
    if !result_indicates_success(name, result_text) {
        return Vec::new();
    }
    if name == "read_files" {
        let paths = read_target_paths(args);
        return if paths.len() == 1 { paths } else { Vec::new() };
    }
    if let Some(edits) = args
        .as_object()
        .and_then(|o| o.get("edits"))
        .and_then(Value::as_array)
    {
        static STATUS_RE: OnceLock<Regex> = OnceLock::new();
        let status_re =
            STATUS_RE.get_or_init(|| Regex::new(r"(?m)^\[(\d+)\] (OK|FAIL|SKIP)\b").unwrap());
        let statuses: Vec<(usize, &str)> = status_re
            .captures_iter(result_text)
            .filter_map(|c| {
                let idx = c.get(1)?.as_str().parse::<usize>().ok()?;
                let st = c.get(2)?.as_str();
                Some((idx, st))
            })
            .collect();
        if statuses.len() != edits.len() {
            return Vec::new();
        }
        let indexes: HashSet<usize> = statuses.iter().map(|(i, _)| *i).collect();
        let zero_based: HashSet<usize> = (0..edits.len()).collect();
        let one_based: HashSet<usize> = (1..=edits.len()).collect();
        let offset = if indexes == zero_based {
            0
        } else if indexes == one_based {
            1
        } else {
            return Vec::new();
        };
        let ok: HashSet<usize> = statuses
            .into_iter()
            .filter(|(_, st)| *st == "OK")
            .map(|(idx, _)| idx - offset)
            .collect();
        let mut out = Vec::new();
        for (index, edit) in edits.iter().enumerate() {
            if ok.contains(&index) {
                if let Some(p) = edit
                    .as_object()
                    .and_then(|e| e.get("path"))
                    .and_then(Value::as_str)
                {
                    out.push(p.to_string());
                }
            }
        }
        return out;
    }
    collect_target_paths(args)
}

pub fn restore_batch_result_indexes(
    content: &str,
    edits: &[Value],
    admitted: &[usize],
    skipped: &BTreeMap<usize, String>,
) -> String {
    static ITEM_RE: OnceLock<Regex> = OnceLock::new();
    static HDR_RE: OnceLock<Regex> = OnceLock::new();
    let item_re = ITEM_RE.get_or_init(|| Regex::new(r"(?m)^\[(\d+)\] (OK|FAIL|SKIP)\b").unwrap());
    let hdr_re = HDR_RE.get_or_init(|| Regex::new(r"^(Applied|Inserted) (\d+)/\d+").unwrap());

    let reindexed = item_re.replace_all(content, |caps: &regex::Captures| {
        let raw_num = caps[1].parse::<usize>().unwrap_or(0);
        if raw_num >= 1 && raw_num - 1 < admitted.len() {
            format!("[{}] {}", admitted[raw_num - 1] + 1, &caps[2])
        } else {
            caps[0].to_string()
        }
    });
    let re_header = hdr_re.replace(&reindexed, |caps: &regex::Captures| {
        format!("{} {}/{}", &caps[1], &caps[2], edits.len())
    });

    let mut lines = Vec::with_capacity(skipped.len());
    for (&index, reason) in skipped {
        let path = edits
            .get(index)
            .and_then(Value::as_object)
            .and_then(|e| e.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        lines.push(format!("[{}] SKIP {}: {}", index + 1, path, reason));
    }
    format!("{re_header}\n{}", lines.join("\n"))
}

pub fn format_read_gate_refusal(fn_name: &str, raw_paths: &[String]) -> String {
    let paths_list = raw_paths.join(", ");
    format!(
        "Error: {fn_name} refused — must read each target file first.\n\
Unread file(s): {paths_list}\n\
Issue read_files for these path(s) in this turn, then re-issue \
{fn_name} in the NEXT turn (a sibling read_files in the same \
parallel batch does not count — its result is not visible to \
this tool call). This guards against patches built from \
guessed/remembered content. Set env TOFU_APPLY_DIFF_READ_GATE=0 \
to disable this check."
    )
}

pub fn format_stale_refusal(fn_name: &str, raw_paths: &[String]) -> String {
    let paths_list = raw_paths.join(", ");
    format!(
        "Error: {fn_name} refused — file changed since your read; re-read it. \
The file changed on disk; the observed content version differs \
from the current content.\n\
Stale file(s): {paths_list}\n\
Writing from the older version could discard changes. Re-read \
the file(s) with read_files, reconcile your edit against the \
current content, then re-issue {fn_name}."
    )
}

pub fn build_download_redirect_blocked(downloader: &str, reason: &str) -> Value {
    let display_command = format!("[cookie-authenticated {downloader} file download intercepted]");
    let tool_content = format!(
        "$ {display_command}\n\
The command was blocked before subprocess spawn: browser cookie \
material may not be replayed through shell HTTP. Reason: {reason}.\n\
Call browser_download_url_to_server({{\"url\":\"<exact file URL>\"}}) instead; \
it automatically selects server HTTP or the logged-in browser.\n\
[exit code: 2]"
    );
    json!({
        "tool_content": tool_content,
        "display_command": display_command,
        "badge": "cookie download blocked",
        "ok": false,
        "receipt": Value::Null,
    })
}

pub fn build_download_redirect_error(
    downloader: &str,
    error_code: &str,
    error_msg: Option<&str>,
    retryable: bool,
    next_action: Option<&str>,
) -> Value {
    let display_command = format!("[cookie-authenticated {downloader} file download intercepted]");
    let error = json!({
        "code": error_code,
        "message": error_msg.filter(|s| !s.is_empty()).unwrap_or("Download failed."),
        "retryable": retryable,
        "nextAction": next_action.filter(|s| !s.is_empty()).unwrap_or(
            "Use browser_download_url_to_server; do not retry with cookie replay."
        ),
    });
    let err_json = canonical_json_string(&error, false);
    let tool_content = format!(
        "$ {display_command}\n\
The cookie-bearing shell command was not executed. Its file \
acquisition was automatically routed to browser_download_url_to_server, \
which failed with:\n\
{err_json}\n\
[exit code: 1]"
    );
    json!({
        "tool_content": tool_content,
        "display_command": display_command,
        "badge": error_code,
        "ok": false,
        "receipt": Value::Null,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_download_redirect_success(
    downloader: &str,
    saved_path: &str,
    size_bytes: i64,
    sha256: &str,
    content_type: &str,
    transport: &str,
    requested_output: &str,
) -> Value {
    let display_command = format!("[cookie-authenticated {downloader} file download intercepted]");
    let receipt = json!({
        "location": "server_staging",
        "path": saved_path,
        "sizeBytes": size_bytes,
        "sha256": sha256,
        "contentType": content_type,
        "transport": transport,
        "temporary": true,
        "requestedDestination": requested_output,
        "destinationWritten": false,
        "nextAction": "The original -o/-O destination was intentionally not written by the transport redirect. If it is the user-approved final path, copy/move this staging file there with an authorized filesystem operation and verify the destination.",
    });
    let receipt_json = canonical_json_string(&receipt, false);
    let tool_content = format!(
        "$ {display_command}\n\
The cookie-bearing shell command was not executed. The file was \
automatically fetched through the canonical server download path:\n\
{receipt_json}\n\
[exit code: 0]"
    );
    json!({
        "tool_content": tool_content,
        "display_command": display_command,
        "badge": "server staged",
        "ok": true,
        "receipt": receipt,
    })
}

pub fn render_bounded_partial_output(
    total: usize,
    prefix: &str,
    suffix: &str,
    limit: usize,
) -> String {
    if total <= limit {
        return format!("{prefix}{suffix}");
    }
    let marker = format!(
        "\n\n… [live output truncated: {} chars total] …\n\n",
        format_commas_usize(total)
    );
    let marker_len = marker.chars().count();
    if marker_len >= limit {
        return marker.chars().take(limit).collect();
    }
    let available = limit - marker_len;
    let prefix_chars = prefix.chars().count();
    let prefix_size = prefix_chars.min((available * 3) / 4);
    let suffix_size = available - prefix_size;
    let head: String = prefix.chars().take(prefix_size).collect();
    let tail: String = if suffix_size > 0 {
        let suffix_chars: Vec<char> = suffix.chars().collect();
        let start = suffix_chars.len().saturating_sub(suffix_size);
        suffix_chars[start..].iter().collect()
    } else {
        String::new()
    };
    format!("{head}{marker}{tail}")
}

pub fn project_output_artifact_spec(
    tool_content: &str,
    artifact_text: &str,
    artifact_ref: Option<&str>,
    size_bytes: usize,
    complete: bool,
    degraded: bool,
    degraded_reason: Option<&str>,
) -> Value {
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static TERMINAL_RE: OnceLock<Regex> = OnceLock::new();
    let prefix_re = PREFIX_RE.get_or_init(|| Regex::new(r"^(\$ [^\n]*\n)").unwrap());
    let terminal_re = TERMINAL_RE.get_or_init(|| {
        Regex::new(
            r"(\n\[Command (?:timed out|aborted by user|interrupted by [^\]]+)\])?(\n\[exit code: -?\d+\])\s*$",
        )
        .unwrap()
    });
    let prefix = prefix_re
        .captures(tool_content)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or("");
    let terminal = terminal_re
        .find(tool_content)
        .map(|m| m.as_str().trim_end())
        .unwrap_or("");
    let notice = if let Some(aref) = artifact_ref.filter(|s| !s.is_empty()) {
        let state = if complete {
            "complete"
        } else {
            "cancellation-partial"
        };
        format!(
            "\n[Output overflow: {} bytes; {state}; artifact_ref={aref}]",
            format_commas_usize(size_bytes)
        )
    } else {
        let reason = degraded_reason
            .filter(|s| !s.is_empty())
            .unwrap_or("storage");
        format!(
            "\n[Output overflow was not retained ({reason}); {} bytes observed]",
            format_commas_usize(size_bytes)
        )
    };
    let suffix = if !terminal.is_empty() {
        format!("{notice}\n{terminal}")
    } else {
        notice
    };
    json!({
        "prefix": prefix,
        "terminal": terminal,
        "visibleText": format!("{prefix}{artifact_text}{suffix}"),
        "sourceCoverage": if complete { "complete" } else { "partial" },
        "retentionCoverage": if degraded { "partial" } else { "complete" },
        "sourceOmitted": !degraded,
    })
}

pub fn parse_code_exec_terminal(cmd: &str, tool_content: &str, backgrounded: bool) -> Value {
    static EXIT_RE: OnceLock<Regex> = OnceLock::new();
    static STRIP_EXIT_RE: OnceLock<Regex> = OnceLock::new();
    static STRIP_TO_RE: OnceLock<Regex> = OnceLock::new();
    static STRIP_INT_RE: OnceLock<Regex> = OnceLock::new();

    let exit_re = EXIT_RE.get_or_init(|| Regex::new(r"\[exit code: (-?\d+)\]\s*$").unwrap());
    let strip_exit_re =
        STRIP_EXIT_RE.get_or_init(|| Regex::new(r"\n?\[exit code: -?\d+\]\s*$").unwrap());
    let strip_to_re =
        STRIP_TO_RE.get_or_init(|| Regex::new(r"(?s)\n?\[Command timed out\].*$").unwrap());
    let strip_int_re = STRIP_INT_RE
        .get_or_init(|| Regex::new(r"(?s)\n?\[Command interrupted by[^\n]*\].*$").unwrap());

    let m_exit = exit_re
        .captures(tool_content)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let timed_out = tool_content.contains("[Command timed out]");
    let interrupted = tool_content.contains("[Command interrupted by");
    let not_run = m_exit.is_none() && !timed_out && !backgrounded;
    let prefix = format!("$ {cmd}\n");
    let raw_output = if let Some(rest) = tool_content.strip_prefix(&prefix) {
        rest
    } else {
        tool_content.split_once('\n').map_or("", |(_, rest)| rest)
    };
    let s1 = strip_exit_re.replace(raw_output, "");
    let s2 = strip_to_re.replace(s1.trim(), "");
    let s3 = strip_int_re.replace(s2.trim(), "");
    let output_text = s3.trim().to_string();
    json!({
        "exitCode": m_exit.unwrap_or_else(|| "?".to_string()),
        "timedOut": timed_out,
        "interrupted": interrupted,
        "notRun": not_run,
        "outputText": output_text,
    })
}

pub fn fabric_logical_path(fn_name: &str, fn_args: &Value) -> String {
    let Some(map) = fn_args.as_object() else {
        return String::new();
    };
    if fn_name == "read_files" {
        for key in ["reads", "paths"] {
            if let Some(entries) = map.get(key).and_then(Value::as_array) {
                if let Some(first) = entries.first() {
                    if let Some(obj) = first.as_object() {
                        return obj
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                    return first.as_str().unwrap_or("").to_string();
                }
            }
        }
    }
    if fn_name == "edit_file" {
        if let Some(edits) = map.get("edits").and_then(Value::as_array) {
            if let Some(first) = edits.first().and_then(Value::as_object) {
                if let Some(p) = first
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return p.to_string();
                }
                return map
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
        }
    }
    if fn_name == "run_command" {
        if let Some(cwd) = map
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return cwd.to_string();
        }
        return map
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }
    map.get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn fabric_operation_kind(fn_name: &str) -> &'static str {
    match fn_name {
        "write_file" | "edit_file" | "apply_diff" | "apply_diffs" | "insert_content"
        | "insert_contents" => "write",
        "run_command" => "execute",
        _ => "read",
    }
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_collect_target_paths(payload: &Value) -> RpcResult<Value> {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    Ok(Value::Array(
        collect_target_paths(fn_args)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn rpc_read_target_paths(payload: &Value) -> RpcResult<Value> {
    let args = payload.get("args").unwrap_or(&Value::Null);
    Ok(Value::Array(
        read_target_paths(args)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn rpc_covered_read_paths(payload: &Value) -> RpcResult<Value> {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    Ok(Value::Array(
        covered_read_paths(fn_args)
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn rpc_result_indicates_success(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(result_indicates_success(
        payload.get("name").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("result_text")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )))
}

pub fn rpc_successful_paths(payload: &Value) -> RpcResult<Value> {
    let paths = successful_paths(
        payload.get("name").and_then(Value::as_str).unwrap_or(""),
        payload.get("args").unwrap_or(&Value::Null),
        payload
            .get("result_text")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    Ok(Value::Array(paths.into_iter().map(Value::String).collect()))
}

pub fn rpc_restore_batch_result_indexes(payload: &Value) -> RpcResult<Value> {
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let empty = Vec::new();
    let edits = payload
        .get("edits")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let admitted: Vec<usize> = payload
        .get("admitted")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect()
        })
        .unwrap_or_default();
    let mut skipped: BTreeMap<usize, String> = BTreeMap::new();
    if let Some(sk) = payload.get("skipped").and_then(Value::as_object) {
        for (k, v) in sk {
            if let Ok(idx) = k.parse::<usize>() {
                skipped.insert(idx, v.as_str().unwrap_or("").to_string());
            }
        }
    }
    Ok(Value::String(restore_batch_result_indexes(
        content, edits, &admitted, &skipped,
    )))
}

pub fn rpc_format_read_gate_refusal(payload: &Value) -> RpcResult<Value> {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let raw_paths: Vec<String> = payload
        .get("raw_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(format_read_gate_refusal(fn_name, &raw_paths)))
}

pub fn rpc_format_stale_refusal(payload: &Value) -> RpcResult<Value> {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let raw_paths: Vec<String> = payload
        .get("raw_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(format_stale_refusal(fn_name, &raw_paths)))
}

pub fn rpc_build_download_redirect_blocked(payload: &Value) -> RpcResult<Value> {
    Ok(build_download_redirect_blocked(
        payload
            .get("downloader")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("reason").and_then(Value::as_str).unwrap_or(""),
    ))
}

pub fn rpc_build_download_redirect_error(payload: &Value) -> RpcResult<Value> {
    Ok(build_download_redirect_error(
        payload
            .get("downloader")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("error_code")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("error_msg").and_then(Value::as_str),
        payload
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("next_action").and_then(Value::as_str),
    ))
}

pub fn rpc_build_download_redirect_success(payload: &Value) -> RpcResult<Value> {
    Ok(build_download_redirect_success(
        payload
            .get("downloader")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("saved_path")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("size_bytes")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        payload.get("sha256").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("content_type")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("requested_output")
            .and_then(Value::as_str)
            .unwrap_or(""),
    ))
}

pub fn rpc_render_bounded_partial_output(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(render_bounded_partial_output(
        payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize,
        payload.get("prefix").and_then(Value::as_str).unwrap_or(""),
        payload.get("suffix").and_then(Value::as_str).unwrap_or(""),
        payload.get("limit").and_then(Value::as_u64).unwrap_or(1) as usize,
    )))
}

pub fn rpc_project_output_artifact_spec(payload: &Value) -> RpcResult<Value> {
    Ok(project_output_artifact_spec(
        payload
            .get("tool_content")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("artifact_text")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("artifact_ref").and_then(Value::as_str),
        payload
            .get("size_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        payload
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        payload
            .get("degraded")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("degraded_reason").and_then(Value::as_str),
    ))
}

pub fn rpc_parse_code_exec_terminal(payload: &Value) -> RpcResult<Value> {
    Ok(parse_code_exec_terminal(
        payload.get("cmd").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("tool_content")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("backgrounded")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    ))
}

pub fn rpc_fabric_logical_path(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(fabric_logical_path(
        payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
        payload.get("fn_args").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_fabric_operation_kind(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(
        fabric_operation_kind(payload.get("fn_name").and_then(Value::as_str).unwrap_or(""))
            .to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_gate_success_and_batch_reindex() {
        assert!(result_indicates_success("read_files", "File: a.py\nhello"));
        assert!(!result_indicates_success(
            "read_files",
            "File: a.py\n[2] Error: missing"
        ));
        assert!(result_indicates_success("apply_diff", "Applied 1/1 edits"));

        let edits = vec![
            json!({"path": "a.py"}),
            json!({"path": "b.py"}),
            json!({"path": "c.py"}),
        ];
        let mut skipped = BTreeMap::new();
        skipped.insert(1, "read first".to_string());
        let out = restore_batch_result_indexes(
            "Applied 2/2 edits\n[1] OK a.py\n[2] OK c.py",
            &edits,
            &[0, 2],
            &skipped,
        );
        assert!(out
            .starts_with("Applied 2/3 edits\n[1] OK a.py\n[3] OK c.py\n[2] SKIP b.py: read first"));
    }

    #[test]
    fn code_exec_terminal_parses_exit_and_strips_markers() {
        let parsed = parse_code_exec_terminal("echo hi", "$ echo hi\nhi\n[exit code: 0]", false);
        assert_eq!(parsed["exitCode"], "0");
        assert_eq!(parsed["notRun"], false);
        assert_eq!(parsed["outputText"], "hi");
    }
}
