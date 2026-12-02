//! DeepSeek Harness Minimal tool schemas, bash shell builders, and editor transforms (`rootless_vm/deepseek_minimal_tools.py`).

use std::path::Path;

use serde_json::{json, Value};

use crate::error::{OpsError, OpsResult};

use super::common::{
    canonical_sha256, normalize_posix_lexical, opt_i64, opt_str, req_str, shlex_quote,
};

const MAX_OUTPUT_CHARS: usize = 16_000;
const MAX_EDIT_FILE_BYTES: i64 = 32 * 1024 * 1024;

const TRUNCATED_MESSAGE: &str = "\
<response clipped><NOTE>To save on context only part of this file has been \
shown to you. You should retry this tool after you have searched inside the \
file with `grep -n` in order to find the line numbers of what you are looking \
for.</NOTE>";

const SHELL_RESET_MESSAGE: &str = "\
The persistent bash shell was reset; the next bash call starts from the \
workspace with a fresh current directory and environment.";

const BASH_DESCRIPTION: &str = "\
Run commands in a bash shell
* When invoking this tool, the contents of the \"command\" parameter does NOT need to be XML-escaped.
* You don't have access to the internet via this tool.
* You do have access to a mirror of common linux and python packages via apt and pip.
* State is persistent across command calls and discussions with the user.
* To inspect a particular line range of a file, e.g. lines 10-25, try 'sed -n 10,25p /path/to/the/file'.
* Please avoid commands that may produce a very large amount of output.
* Please run long lived commands in the background, e.g. 'sleep 10 &' or start a server in the background.";

const EDITOR_DESCRIPTION: &str = "\
Custom editing tool for viewing, creating and editing files
* State is persistent across command calls and discussions with the user
* If `path` is a file, `view` displays the result of applying `cat -n`. If `path` is a directory, `view` lists non-hidden files and directories up to 2 levels deep
* The `create` command cannot be used if the specified `path` already exists as a file
* If a `command` generates a long output, it will be truncated and marked with `<response clipped>`

Notes for using the `str_replace` command:
* The `old_str` parameter should match EXACTLY one or more consecutive lines from the original file. Be mindful of whitespaces!
* If the `old_str` parameter is not unique in the file, the replacement will not be performed. Make sure to include enough context in `old_str` to make it unique
* The `new_str` parameter should contain the edited lines that should replace the `old_str`";

pub fn minimal_tools_json() -> (Value, Value, Value) {
    let bash = json!({
        "type": "function",
        "function": {
            "name": "bash",
            "description": BASH_DESCRIPTION,
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The bash command to run. Relative path is preferred in the command.",
                    }
                },
                "required": ["command"],
                "additionalProperties": false,
            },
        },
    });
    let editor = json!({
        "type": "function",
        "function": {
            "name": "str_replace_editor",
            "description": EDITOR_DESCRIPTION,
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "enum": ["view", "create", "str_replace", "insert"],
                        "description": "The commands to run. Allowed options are: `view`, `create`, `str_replace`, `insert`.",
                    },
                    "path": {
                        "type": "string",
                        "description": "Absolute path to file or directory, e.g. `/repo/file.py` or `/repo`.",
                    },
                    "file_text": {
                        "type": "string",
                        "description": "Required parameter of `create` command, with the content of the file to be created.",
                    },
                    "insert_line": {
                        "type": "integer",
                        "description": "Required parameter of `insert` command. The `new_str` will be inserted AFTER the line `insert_line` of `path`.",
                    },
                    "new_str": {
                        "type": "string",
                        "description": "Optional parameter of `str_replace` command containing the new string (if not given, no string will be added). Required parameter of `insert` command containing the string to insert.",
                    },
                    "old_str": {
                        "type": "string",
                        "description": "Required parameter of `str_replace` command containing the string in `path` to replace.",
                    },
                    "view_range": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "description": "Optional parameter of `view` command when `path` points to a file. If none is given, the full file is shown. If provided, the file will be shown in the indicated line number range, e.g. [11, 12] will show lines 11 and 12. Indexing at 1 to start. Setting `[start_line, -1]` shows all lines from `start_line` to the end of the file.",
                    },
                },
                "required": ["command", "path"],
                "additionalProperties": false,
            },
        },
    });
    let list = Value::Array(vec![bash.clone(), editor.clone()]);
    (bash, editor, list)
}

fn maybe_truncate_inner(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= MAX_OUTPUT_CHARS {
        content.to_string()
    } else {
        let head: String = chars[..MAX_OUTPUT_CHARS].iter().collect();
        format!("{head}{TRUNCATED_MESSAGE}")
    }
}

fn ansi_c_quote_inner(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    format!("$'{escaped}'")
}

pub fn op_minimal_tools_schema(_payload: &Value) -> OpsResult<Value> {
    let (bash, editor, list) = minimal_tools_json();
    let digest = canonical_sha256(&list)?;
    Ok(json!({
        "max_output_chars": MAX_OUTPUT_CHARS,
        "max_edit_file_bytes": MAX_EDIT_FILE_BYTES,
        "truncated_message": TRUNCATED_MESSAGE,
        "shell_reset_message": SHELL_RESET_MESSAGE,
        "bash_description": BASH_DESCRIPTION,
        "editor_description": EDITOR_DESCRIPTION,
        "bash_tool": bash,
        "str_replace_editor_tool": editor,
        "minimal_tools": list,
        "digest": digest,
    }))
}

pub fn op_minimal_tools_text(payload: &Value) -> OpsResult<Value> {
    let action = req_str(payload, "action")?;
    match action {
        "maybe_truncate" => Ok(Value::String(maybe_truncate_inner(req_str(
            payload, "content",
        )?))),
        "ansi_c_quote" => Ok(Value::String(ansi_c_quote_inner(req_str(
            payload, "value",
        )?))),
        "validate_path" => {
            let Some(val) = payload.get("value").and_then(Value::as_str) else {
                return Err(OpsError::value_error("path must be a non-empty string"));
            };
            if val.trim().is_empty() {
                return Err(OpsError::value_error("path must be a non-empty string"));
            }
            let norm = normalize_posix_lexical(val);
            if !Path::new(&norm).is_absolute() {
                return Err(OpsError::value_error(format!(
                    "The path {val} is not an absolute path, it should start with `/`. \
                     Maybe you meant /{val}?"
                )));
            }
            Ok(Value::String(norm))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown minimal_tools text action: {action}"
        ))),
    }
}

pub fn op_minimal_bash_cmd(payload: &Value) -> OpsResult<Value> {
    let action = req_str(payload, "action")?;
    let root = opt_str(payload, "root").unwrap_or("");
    let fifo = format!("{root}/input.fifo");
    let output = format!("{root}/output.log");
    let shell_pid = format!("{root}/shell.pid");
    let keeper_pid = format!("{root}/keeper.pid");

    match action {
        "start" => {
            let cmd = format!(
                "set -eu; \
                 rm -rf {rq}; \
                 mkdir -m 700 {rq}; \
                 mkfifo -m 600 {fq}; \
                 : > {oq}; \
                 ( setsid /bin/bash --noprofile --norc < {fq} >> {oq} 2>&1 & echo $! > {sq} ); \
                 ( setsid tail -f /dev/null > {fq} 2>/dev/null & echo $! > {kq} ); \
                 sleep 0.1; \
                 kill -0 \"$(cat {sq})\"",
                rq = shlex_quote(root),
                fq = shlex_quote(&fifo),
                oq = shlex_quote(&output),
                sq = shlex_quote(&shell_pid),
                kq = shlex_quote(&keeper_pid),
            );
            Ok(json!({ "command": cmd }))
        }
        "status_cmd" => {
            let end_marker = req_str(payload, "end_marker")?;
            let cmd = format!(
                "grep -F {} {} | tail -n 1",
                shlex_quote(end_marker),
                shlex_quote(&output)
            );
            Ok(json!({ "command": cmd }))
        }
        "parse_status" => {
            let rc = opt_i64(payload, "return_code").unwrap_or(-1);
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            let end_marker = req_str(payload, "end_marker")?;
            if rc != 0 || stdout.is_empty() {
                return Ok(json!({ "status": Value::Null }));
            }
            let tail = stdout.trim().rsplit(end_marker).next().unwrap_or("");
            let parsed = tail.parse::<i64>().ok();
            Ok(json!({ "status": parsed }))
        }
        "alive_cmd" => {
            let sq = shlex_quote(&shell_pid);
            Ok(json!({ "command": format!("test -s {sq} && kill -0 \"$(cat {sq})\"") }))
        }
        "capture_cmd" => {
            let start_marker = req_str(payload, "start_marker")?;
            let end_marker = req_str(payload, "end_marker")?;
            let cmd = format!(
                "awk -v start={} -v end={} \
                 '$0 == start {{seen=1; next}} seen && index($0,end)==1 {{exit}} seen {{print}}' {} \
                 | head -c {}",
                shlex_quote(start_marker),
                shlex_quote(end_marker),
                shlex_quote(&output),
                MAX_OUTPUT_CHARS + 1
            );
            Ok(json!({ "command": cmd }))
        }
        "format_capture" => {
            let stdout = opt_str(payload, "stdout").unwrap_or("");
            let trimmed = stdout.strip_suffix('\n').unwrap_or(stdout);
            Ok(json!({ "rendered": maybe_truncate_inner(trimmed) }))
        }
        "reset_cmd" => {
            let sq = shlex_quote(&shell_pid);
            let kq = shlex_quote(&keeper_pid);
            let rq = shlex_quote(root);
            let cmd = format!(
                "for path in {sq} {kq}; do \
                 if test -s \"$path\"; then \
                 pid=$(cat \"$path\"); \
                 case \"$pid\" in \"\"|*[!0-9]*) continue ;; esac; \
                 kill -TERM -- \"-$pid\" 2>/dev/null || true; \
                 fi; \
                 done; \
                 sleep 0.2; \
                 for path in {sq} {kq}; do \
                 if test -s \"$path\"; then \
                 pid=$(cat \"$path\"); \
                 case \"$pid\" in \"\"|*[!0-9]*) continue ;; esac; \
                 kill -KILL -- \"-$pid\" 2>/dev/null || true; \
                 fi; \
                 done; \
                 rm -rf {rq}"
            );
            Ok(json!({ "command": cmd }))
        }
        "prepare_run" => {
            let Some(command) = payload.get("command").and_then(Value::as_str) else {
                return Err(OpsError::value_error(
                    "Parameter `command` is required for command: bash",
                ));
            };
            if command.trim().is_empty() {
                return Err(OpsError::value_error(
                    "Parameter `command` is required for command: bash",
                ));
            }
            if command.chars().count() > 256 * 1024 {
                return Err(OpsError::value_error(
                    "bash command exceeds the 256 KiB safety limit",
                ));
            }
            let nonce = req_str(payload, "nonce")?;
            let start_marker = format!("__DSH_PERSISTENT_BASH_START_{nonce}__");
            let end_marker = format!("__DSH_PERSISTENT_BASH_END_{nonce}:");
            let command_file = format!("{root}/command-{nonce}.sh");
            let wrapper = format!(
                "printf '%s\\n' {}; eval -- {}; __dsh_persistent_bash_status=$?; printf '%s%s\\n' {} \"$__dsh_persistent_bash_status\"\n",
                ansi_c_quote_inner(&start_marker),
                ansi_c_quote_inner(command),
                ansi_c_quote_inner(&end_marker),
            );
            let submit_cmd = format!(
                ": > {}; printf '%s\\n' {} > {}",
                shlex_quote(&output),
                shlex_quote(&format!("source {command_file}")),
                shlex_quote(&fifo),
            );
            let cleanup_cmd = format!("rm -f {}", shlex_quote(&command_file));
            Ok(json!({
                "start_marker": start_marker,
                "end_marker": end_marker,
                "command_file": command_file,
                "wrapper": wrapper,
                "submit_cmd": submit_cmd,
                "cleanup_cmd": cleanup_cmd,
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown minimal_bash action: {action}"
        ))),
    }
}

pub fn op_minimal_editor_op(payload: &Value) -> OpsResult<Value> {
    let action = req_str(payload, "action")?;
    match action {
        "kind_cmd" => {
            let q = shlex_quote(req_str(payload, "path")?);
            let cmd = format!(
                "if test -d {q}; then printf 'directory'; \
                 elif test -f {q}; then printf 'file|'; stat -c '%s|%a' {q}; \
                 elif test -e {q}; then printf 'other'; else printf 'absent'; fi"
            );
            Ok(json!({ "command": cmd }))
        }
        "parse_kind" => {
            let stdout = opt_str(payload, "stdout").unwrap_or("absent").trim();
            let fields: Vec<&str> = stdout.split('|').collect();
            if fields.first().copied() != Some("file") {
                return Ok(json!({
                    "kind": fields.first().copied().unwrap_or("absent"),
                    "size": Value::Null,
                    "mode": Value::Null,
                }));
            }
            let size = fields
                .get(1)
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(|| OpsError::value_error("invalid stat size"))?;
            let mode = fields
                .get(2)
                .and_then(|s| i64::from_str_radix(s, 8).ok())
                .ok_or_else(|| OpsError::value_error("invalid stat mode"))?;
            Ok(json!({ "kind": "file", "size": size, "mode": mode }))
        }
        "dir_view_cmd" => {
            let q = shlex_quote(req_str(payload, "path")?);
            let cmd = format!(
                "find {q} -mindepth 0 -maxdepth 2 \
                 \\( -name '.*' -o -name node_modules -o -name __pycache__ \\) -prune -o \
                 -printf '%y\\t%p\\n' | LC_ALL=C sort"
            );
            Ok(json!({ "command": cmd }))
        }
        "format_dir_view" => {
            let path = req_str(payload, "path")?;
            let listing = maybe_truncate_inner(opt_str(payload, "stdout").unwrap_or(""));
            Ok(json!({
                "output": format!(
                    "Here're the files and directories up to 2 levels deep in \
                     {path}, excluding hidden items, node_modules, and Python cache \
                     directories:\n{listing}\n"
                )
            }))
        }
        "replace_cmd" => {
            let mode = opt_i64(payload, "mode").unwrap_or(0o644);
            let remote_temp = req_str(payload, "remote_temp")?;
            let path = req_str(payload, "path")?;
            Ok(json!({
                "command": format!("chmod {mode:o} {} && mv -f {} {}", shlex_quote(remote_temp), shlex_quote(remote_temp), shlex_quote(path)),
                "cleanup": format!("rm -f {}", shlex_quote(remote_temp)),
            }))
        }
        "create_cmd" => {
            let remote_temp = req_str(payload, "remote_temp")?;
            let path = req_str(payload, "path")?;
            Ok(json!({
                "command": format!("ln {} {} && rm -f {}", shlex_quote(remote_temp), shlex_quote(path), shlex_quote(remote_temp)),
                "cleanup": format!("rm -f {}", shlex_quote(remote_temp)),
            }))
        }
        "view_file" => {
            let path = req_str(payload, "path")?;
            let content = req_str(payload, "content")?;
            let all_lines: Vec<&str> = content.split('\n').collect();
            let total_lines = all_lines.len() as i64;
            let mut prompt = format!(
                "Here's the content of {path} with line numbers (which has a total of {total_lines} lines)"
            );
            let mut initial: i64 = 1;
            let slice: &[&str] = match payload.get("view_range") {
                None | Some(Value::Null) => &all_lines,
                Some(vr) => {
                    let Some(arr) = vr.as_array() else {
                        return Err(OpsError::value_error(
                            "Invalid `view_range`. It should be a list of two integers.",
                        ));
                    };
                    if arr.len() != 2 || arr.iter().any(|v| v.is_boolean() || v.as_i64().is_none())
                    {
                        return Err(OpsError::value_error(
                            "Invalid `view_range`. It should be a list of two integers.",
                        ));
                    }
                    let start = arr[0].as_i64().unwrap();
                    let end = arr[1].as_i64().unwrap();
                    let vr_repr = format!("[{start}, {end}]");
                    if start < 1 || start > total_lines {
                        return Err(OpsError::value_error(format!(
                            "Invalid `view_range`: {vr_repr}. Its first element `{start}` \
                             should be within the range of lines of the file: [1, {total_lines}]"
                        )));
                    }
                    if end > total_lines {
                        return Err(OpsError::value_error(format!(
                            "Invalid `view_range`: {vr_repr}. Its second element `{end}` \
                             should be smaller than the number of lines in the file: `{total_lines}`"
                        )));
                    }
                    if end != -1 && end < start {
                        return Err(OpsError::value_error(format!(
                            "Invalid `view_range`: {vr_repr}. Its second element `{end}` \
                             should be larger or equal than its first `{start}`"
                        )));
                    }
                    initial = start;
                    prompt.push_str(&format!(" with view_range=[{start}, {end}]"));
                    if end == -1 {
                        &all_lines[(start - 1) as usize..]
                    } else {
                        &all_lines[(start - 1) as usize..end as usize]
                    }
                }
            };
            let numbered = slice
                .iter()
                .enumerate()
                .map(|(idx, line)| format!("{:6}  {line}", initial + idx as i64))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(json!({ "output": maybe_truncate_inner(&format!("{prompt}:\n{numbered}\n")) }))
        }
        "str_replace" => {
            let path = req_str(payload, "path")?;
            let before = req_str(payload, "before")?;
            let Some(old_str) = payload.get("old_str").and_then(Value::as_str) else {
                return Err(OpsError::value_error(
                    "Parameter `old_str` is required for command: str_replace",
                ));
            };
            if old_str.is_empty() {
                return Err(OpsError::value_error(
                    "Parameter `old_str` is empty for command: str_replace",
                ));
            }
            let new_str = match payload.get("new_str") {
                None | Some(Value::Null) => "",
                Some(Value::String(s)) => s.as_str(),
                Some(_) => {
                    return Err(OpsError::value_error(
                        "Parameter `new_str` must be a string",
                    ))
                }
            };
            let mut offsets: Vec<usize> = Vec::new();
            let mut cursor: usize = 0;
            while let Some(rel) = before[cursor..].find(old_str) {
                let abs = cursor + rel;
                offsets.push(abs);
                cursor = abs + old_str.len();
            }
            if offsets.is_empty() {
                return Err(OpsError::value_error(format!(
                    "No replacement was performed, old_str `{old_str}` did not appear verbatim in {path}."
                )));
            }
            if offsets.len() > 1 {
                let lines: Vec<String> = offsets
                    .iter()
                    .map(|&off| (before[..off].matches('\n').count() + 1).to_string())
                    .collect();
                return Err(OpsError::value_error(format!(
                    "No replacement was performed. Multiple occurrences of old_str `{old_str}` \
                     in lines [{}]. Please ensure it is unique",
                    lines.join(", ")
                )));
            }
            let off = offsets[0];
            let mut after = String::with_capacity(before.len() - old_str.len() + new_str.len());
            after.push_str(&before[..off]);
            after.push_str(new_str);
            after.push_str(&before[off + old_str.len()..]);
            Ok(json!({
                "after": after,
                "message": format!("The file {path} has been edited successfully."),
            }))
        }
        "insert" => {
            let path = req_str(payload, "path")?;
            let before = req_str(payload, "before")?;
            let Some(insert_line) = opt_i64(payload, "insert_line") else {
                return Err(OpsError::value_error(
                    "Parameter `insert_line` is required for command: insert",
                ));
            };
            let Some(new_str) = payload.get("new_str").and_then(Value::as_str) else {
                return Err(OpsError::value_error(
                    "Parameter `new_str` is required for command: insert",
                ));
            };
            let lines: Vec<&str> = before.split('\n').collect();
            if insert_line < 0 || insert_line > lines.len() as i64 {
                return Err(OpsError::value_error(format!(
                    "Invalid `insert_line` parameter: {insert_line}. It should be within the range of lines of the file: [0, {}]",
                    lines.len()
                )));
            }
            let idx = insert_line as usize;
            let mut combined: Vec<&str> = Vec::with_capacity(lines.len() + 4);
            combined.extend_from_slice(&lines[..idx]);
            combined.extend(new_str.split('\n'));
            combined.extend_from_slice(&lines[idx..]);
            Ok(json!({
                "after": combined.join("\n"),
                "message": format!("The file {path} has been edited successfully."),
            }))
        }
        _ => Err(OpsError::value_error(format!(
            "unknown minimal_editor action: {action}"
        ))),
    }
}
