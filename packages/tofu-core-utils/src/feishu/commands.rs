//! Pure-Rust Feishu slash-command routing, parsing, and response formatting.

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::feishu::{
    char_len, char_slice_prefix, normpath_basename, opt_bool, opt_str, opt_str_vec,
};

const HELP_TEXT: &str = "\
📖 **命令列表**\n\n\
`/help`      — 显示此帮助\n\
`/status`    — 当前模式/模型\n\
`/history`   — 显示对话历史\n\
`/clear`     — 清除对话\n\
`/model <名>` — 切换模型\n\
`/tool`      — 切换到工具模式\n\
`/chat`      — 切换到聊天模式\n\
`/project`   — 选择/切换项目\n\
`/ls [path]` — 列出文件\n\
`/cat <file>` — 查看文件\n\
`/grep <pattern> [path]` — 搜索文件\n";

const REFUSED_REPLY: &str = "⛔ 命令仅限已绑定的应用用户本人使用";
const COMMAND_ERROR_REPLY: &str = "❌ 命令执行失败，请稍后重试";

pub(crate) fn canonical_menu_map() -> [(&'static str, &'static str); 9] {
    [
        ("help", "/help"),
        ("status", "/status"),
        ("model", "/model"),
        ("tool", "/tool"),
        ("chat", "/chat"),
        ("clear", "/clear"),
        ("ls", "/ls ."),
        ("history", "/history"),
        ("project", "/project"),
    ]
}

fn split_whitespace_once(s: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        None => Some((trimmed, None)),
        Some(idx) => {
            let first = &trimmed[..idx];
            let rest = trimmed[idx..].trim_start();
            if rest.is_empty() {
                Some((first, None))
            } else {
                Some((first, Some(rest)))
            }
        }
    }
}

fn rest_after_prefix<'a>(text_stripped: &'a str, prefix: &str) -> &'a str {
    text_stripped
        .strip_prefix(prefix)
        .unwrap_or_default()
        .trim()
}

/// Match raw text against registered slash-command prefixes and check owner authority.
pub(crate) fn op_command_route(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or_default();
    let is_owner = opt_bool(payload, "is_owner").unwrap_or(false);
    let open_id = opt_str(payload, "open_id").unwrap_or_default();
    let prefixes = opt_str_vec(payload, "prefixes");

    let text_stripped = text.trim();
    for prefix in &prefixes {
        let matched = text_stripped == prefix
            || text_stripped
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.starts_with(' '));
        if matched {
            if !is_owner {
                return Ok(json!({
                    "matched": true,
                    "refused": true,
                    "prefix": prefix,
                    "text_stripped": text_stripped,
                    "open_id_short": char_slice_prefix(open_id, 12),
                    "reply": REFUSED_REPLY,
                    "error_reply": COMMAND_ERROR_REPLY,
                }));
            }
            return Ok(json!({
                "matched": true,
                "refused": false,
                "prefix": prefix,
                "text_stripped": text_stripped,
                "open_id_short": char_slice_prefix(open_id, 12),
                "reply": Value::Null,
                "error_reply": COMMAND_ERROR_REPLY,
            }));
        }
    }

    Ok(json!({
        "matched": false,
        "refused": false,
        "prefix": Value::Null,
        "text_stripped": text_stripped,
        "reply": Value::Null,
        "error_reply": COMMAND_ERROR_REPLY,
    }))
}

/// Parse arguments for a matched slash command (`/model`, `/project`, `/ls`, `/cat`, `/grep`).
pub(crate) fn op_command_parse(payload: &Value) -> CoreUtilsResult<Value> {
    let command = opt_str(payload, "command")
        .ok_or_else(|| CoreUtilsError::value_error("command is required"))?;
    let text_stripped = opt_str(payload, "text_stripped").unwrap_or_default().trim();

    match command {
        "/help" => Ok(json!({ "reply": HELP_TEXT })),
        "/model" => match split_whitespace_once(text_stripped) {
            Some((_, Some(arg))) => {
                let new_model = arg.trim();
                Ok(json!({
                    "has_arg": true,
                    "model": new_model,
                    "reply": format!("✅ 模型已切换: `{new_model}`"),
                }))
            }
            _ => Ok(json!({ "has_arg": false })),
        },
        "/project" => match split_whitespace_once(text_stripped) {
            Some((_, Some(arg))) => Ok(json!({
                "has_arg": true,
                "requested": arg.trim(),
            })),
            _ => Ok(json!({ "has_arg": false })),
        },
        "/ls" => {
            let arg = rest_after_prefix(text_stripped, "/ls");
            let path = if arg.is_empty() { "." } else { arg };
            Ok(json!({
                "ok": true,
                "path": path,
                "label": path,
                "tool": "list_dir",
                "fn_args": { "path": path },
            }))
        }
        "/cat" => {
            let after = rest_after_prefix(text_stripped, "/cat");
            let parts: Vec<&str> = after.split_whitespace().collect();
            if parts.is_empty() {
                return Ok(json!({
                    "ok": false,
                    "reply": "💡 用法: `/cat file.py [start:end]`",
                }));
            }
            let file_path = parts[0];
            let mut fn_args = Map::new();
            fn_args.insert("path".into(), Value::String(file_path.to_owned()));
            let mut debug_note: Option<String> = None;

            if parts.len() > 1 {
                let range_str = parts[1];
                if range_str.contains(':') {
                    let segs: Vec<&str> = range_str.split(':').collect();
                    let parsed = match segs.as_slice() {
                        [s, e] => s.parse::<i64>().ok().zip(e.parse::<i64>().ok()),
                        _ => None,
                    };
                    if let Some((start, end)) = parsed {
                        fn_args.insert("start_line".into(), json!(start));
                        fn_args.insert("end_line".into(), json!(end));
                    } else {
                        debug_note = Some(format!("Invalid line range {range_str:?} — ignoring"));
                    }
                } else if let Ok(start) = parts[1].parse::<i64>() {
                    fn_args.insert("start_line".into(), json!(start));
                    if let Some(end_str) = parts.get(2) {
                        if let Ok(end) = end_str.parse::<i64>() {
                            fn_args.insert("end_line".into(), json!(end));
                        } else {
                            debug_note =
                                Some(format!("Non-numeric line spec in {parts:?} — ignoring"));
                        }
                    }
                } else {
                    debug_note = Some(format!("Non-numeric line spec in {parts:?} — ignoring"));
                }
            }

            Ok(json!({
                "ok": true,
                "file_path": file_path,
                "label": file_path,
                "tool": "read_files",
                "fn_args": { "reads": [Value::Object(fn_args)] },
                "debug_note": debug_note,
            }))
        }
        "/grep" => {
            let after = rest_after_prefix(text_stripped, "/grep");
            let Some((pattern, path_opt)) = split_whitespace_once(after) else {
                return Ok(json!({
                    "ok": false,
                    "reply": "💡 用法: `/grep pattern [path]`",
                }));
            };
            let mut fn_args = Map::new();
            fn_args.insert("pattern".into(), Value::String(pattern.to_owned()));
            if let Some(p) = path_opt {
                fn_args.insert("path".into(), Value::String(p.to_owned()));
            }
            Ok(json!({
                "ok": true,
                "pattern": pattern,
                "label": pattern,
                "tool": "search_files",
                "fn_args": Value::Object(fn_args),
            }))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unsupported command parse target: {command}"
        ))),
    }
}

/// Format Feishu slash-command replies in pure Rust.
pub(crate) fn op_command_format(payload: &Value) -> CoreUtilsResult<Value> {
    let kind = opt_str(payload, "kind")
        .ok_or_else(|| CoreUtilsError::value_error("format kind is required"))?;

    match kind {
        "help" => Ok(json!({ "reply": HELP_TEXT })),
        "status" => {
            let model = opt_str(payload, "model").unwrap_or_default();
            let mode = opt_str(payload, "mode").unwrap_or_default();
            let project = opt_str(payload, "project").unwrap_or_default();
            let project_line = if project.is_empty() {
                "📁 项目: 未选择（用 `/project` 选择已登记的项目）\n".to_owned()
            } else {
                let base = project.rsplit('/').next().unwrap_or(project);
                format!("📁 项目: `{base}`\n   路径: `{project}`\n")
            };
            let reply =
                format!("📊 **状态**\n\n🤖 模型: `{model}`\n🔧 模式: `{mode}`\n{project_line}");
            Ok(json!({ "reply": reply }))
        }
        "history" => {
            let items = payload
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                return Ok(json!({ "reply": "📭 对话历史为空" }));
            }
            let start = items.len().saturating_sub(10);
            let mut lines: Vec<String> = Vec::new();
            for item in &items[start..] {
                let role = item.get("role").and_then(Value::as_str).unwrap_or_default();
                let icon = if role == "user" { "👤" } else { "🤖" };
                let raw_content = item
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut preview = char_slice_prefix(raw_content, 100).to_owned();
                if char_len(raw_content) > 100 {
                    preview.push_str("...");
                }
                lines.push(format!("{icon} {preview}"));
            }
            let reply = format!("📜 **最近 {} 条消息**\n\n{}", lines.len(), lines.join("\n"));
            Ok(json!({ "reply": reply }))
        }
        "clear" => Ok(json!({ "reply": "🗑️ 对话已清除，开始新会话" })),
        "model_current" => {
            let model = opt_str(payload, "model").unwrap_or_default();
            Ok(json!({
                "reply": format!("🤖 当前模型: `{model}`\n💡 用法: `/model gpt-4o`"),
            }))
        }
        "tool" => {
            let has_project = opt_bool(payload, "has_project").unwrap_or(false);
            let reply = if has_project {
                "🔧 已切换到工具模式 (可执行代码、搜索等)"
            } else {
                "🔧 已切换到工具模式；尚未选择已登记的项目，用 `/project` 选择后才能使用项目工具"
            };
            Ok(json!({ "reply": reply }))
        }
        "chat" => Ok(json!({ "reply": "💬 已切换到聊天模式" })),
        "project_picker" => {
            let projects = opt_str_vec(payload, "projects");
            if projects.is_empty() {
                return Ok(json!({
                    "reply": "📁 还没有已登记的项目：先在 Tofu 中打开项目，再用 `/project <名称>` 选择",
                }));
            }
            let mut lines = vec![format!("📁 **已登记的项目** (共{}个)\n", projects.len())];
            for (idx, path) in projects.iter().enumerate() {
                let name = normpath_basename(path);
                lines.push(format!("  {}. `{name}` — `{path}`", idx + 1));
            }
            lines.push("\n💡 回复 `/project <名称或路径>` 切换项目".to_owned());
            Ok(json!({ "reply": lines.join("\n") }))
        }
        "project_switch" => {
            let requested = opt_str(payload, "requested").unwrap_or_default();
            let check_isdir = opt_bool(payload, "check_isdir").unwrap_or(true);
            let mut matches = opt_str_vec(payload, "matches");
            if check_isdir {
                matches.retain(|p| Path::new(p).is_dir());
            }
            if matches.len() > 1 {
                let listed: Vec<String> = matches.iter().map(|p| format!("  `{p}`")).collect();
                let reply = format!(
                    "❌ 多个已登记的项目同名，请使用完整路径:\n{}",
                    listed.join("\n")
                );
                return Ok(json!({ "ok": false, "selected": Value::Null, "reply": reply }));
            }
            if matches.is_empty() {
                let reply =
                    format!("❌ 不是已登记的项目: `{requested}`\n💡 用 `/project` 查看可选项目");
                return Ok(json!({ "ok": false, "selected": Value::Null, "reply": reply }));
            }
            let selected = matches.remove(0);
            let name = normpath_basename(&selected);
            let reply = format!("✅ 项目已切换: `{name}`\n📁 `{selected}`");
            Ok(json!({ "ok": true, "selected": selected, "reply": reply }))
        }
        "tool_output" => {
            let tool_kind = opt_str(payload, "tool_kind").unwrap_or_default();
            let label = opt_str(payload, "label").unwrap_or_default();
            let result = opt_str(payload, "result").unwrap_or_default();
            let icon = match tool_kind {
                "ls" => "📂",
                "cat" => "📄",
                "grep" => "🔍",
                _ => "🔧",
            };
            Ok(json!({
                "reply": format!("{icon} `{label}`\n```\n{result}\n```"),
            }))
        }
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown feishu format kind: {kind}"
        ))),
    }
}

/// Map a Feishu bot menu event key to its slash-command string.
pub(crate) fn op_menu_command(payload: &Value) -> CoreUtilsResult<Value> {
    let event_key = opt_str(payload, "event_key").unwrap_or_default();
    if event_key.is_empty() {
        return Ok(json!({ "cmd_text": "" }));
    }
    if let Some(custom) = payload.get("menu_map").and_then(Value::as_object) {
        if let Some(mapped) = custom.get(event_key).and_then(Value::as_str) {
            return Ok(json!({ "cmd_text": mapped }));
        }
        return Ok(json!({ "cmd_text": format!("/{event_key}") }));
    }
    for (key, cmd) in canonical_menu_map() {
        if key == event_key {
            return Ok(json!({ "cmd_text": cmd }));
        }
    }
    Ok(json!({ "cmd_text": format!("/{event_key}") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_enforces_word_boundary_and_owner_gate() {
        let prefixes = json!(["/help", "/status", "/model"]);
        let miss = op_command_route(&json!({
            "text": "/helpme",
            "is_owner": true,
            "open_id": "ou_1",
            "prefixes": prefixes
        }))
        .unwrap();
        assert_eq!(miss["matched"], json!(false));

        let refused = op_command_route(&json!({
            "text": "  /status  ",
            "is_owner": false,
            "open_id": "ou_guest_1234567890",
            "prefixes": prefixes
        }))
        .unwrap();
        assert_eq!(refused["matched"], json!(true));
        assert_eq!(refused["refused"], json!(true));
        assert!(refused["reply"].as_str().unwrap().contains("仅限"));

        let ok = op_command_route(&json!({
            "text": "/model gpt-4o",
            "is_owner": true,
            "open_id": "ou_owner",
            "prefixes": prefixes
        }))
        .unwrap();
        assert_eq!(ok["matched"], json!(true));
        assert_eq!(ok["refused"], json!(false));
        assert_eq!(ok["prefix"], json!("/model"));
    }

    #[test]
    fn parse_cat_colon_and_space_ranges() {
        let colon = op_command_parse(&json!({
            "command": "/cat",
            "text_stripped": "/cat a.py 10:20"
        }))
        .unwrap();
        assert_eq!(
            colon["fn_args"],
            json!({"reads": [{"path": "a.py", "start_line": 10, "end_line": 20}]})
        );

        let space = op_command_parse(&json!({
            "command": "/cat",
            "text_stripped": "/cat a.py 5 15"
        }))
        .unwrap();
        assert_eq!(
            space["fn_args"],
            json!({"reads": [{"path": "a.py", "start_line": 5, "end_line": 15}]})
        );

        let empty = op_command_parse(&json!({
            "command": "/cat",
            "text_stripped": "/cat"
        }))
        .unwrap();
        assert_eq!(empty["ok"], json!(false));
    }

    #[test]
    fn parse_grep_and_ls_arguments() {
        let grep = op_command_parse(&json!({
            "command": "/grep",
            "text_stripped": "/grep TODO src/my dir"
        }))
        .unwrap();
        assert_eq!(
            grep["fn_args"],
            json!({"pattern": "TODO", "path": "src/my dir"})
        );

        let ls_default = op_command_parse(&json!({
            "command": "/ls",
            "text_stripped": "/ls"
        }))
        .unwrap();
        assert_eq!(ls_default["path"], json!("."));
    }

    #[test]
    fn format_history_truncates_unicode_at_100_chars() {
        let long_cn = "中".repeat(120);
        let out = op_command_format(&json!({
            "kind": "history",
            "history": [{"role": "user", "content": long_cn}]
        }))
        .unwrap();
        let reply = out["reply"].as_str().unwrap();
        assert!(reply.contains(&format!("{}...", "中".repeat(100))));
    }
}
