//! Cause translation for executor-startup failures (`task_start_failed`).

use serde_json::{Map, Value};

use crate::error::CoreUtilsResult;

const CAUSE_MESSAGE_MAX: usize = 140;

const STORAGE_HINT: &str = concat!(
    "解决办法 / How to fix:\n",
    "• 本次请求已安全终止，没有后台任务仍在运行。失败原因：存储服务在任务启动时",
    "未能完成读写（存储进程崩溃、被重启或暂时过载）。请点击 Retry；若反复出现，",
    "请查看 logs/error.log 中的存储错误，必要时重启服务。\n\n",
    "• This request was settled safely and no background task is still ",
    "running. Startup failed because the storage service could not complete ",
    "startup I/O (the storage process crashed, was restarted, or is ",
    "temporarily overloaded). Click Retry; if it recurs, check the storage ",
    "errors in logs/error.log and restart the server if needed."
);

const SHUTDOWN_HINT: &str = concat!(
    "解决办法 / How to fix:\n",
    "• 服务器正在关闭或重启，新任务未能启动——这不是您的请求本身的问题。",
    "请等待服务恢复后点击 Retry。\n\n",
    "• The server was shutting down or restarting, so the new task could ",
    "not start — this is not a problem with your request. Wait for the ",
    "server to come back, then click Retry."
);

fn is_py_whitespace(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

pub fn clip_cause_message(text: &str) -> String {
    let collapsed = text
        .split(is_py_whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= CAUSE_MESSAGE_MAX {
        return collapsed;
    }
    let mut clipped: String = collapsed.chars().take(CAUSE_MESSAGE_MAX - 1).collect();
    clipped.push('…');
    clipped
}

pub fn task_start_failure_cause(
    type_name: &str,
    raw_message: &str,
    code: &str,
    user_hint: Option<&str>,
) -> (String, Option<String>) {
    let type_lower = type_name.to_lowercase();
    let source_text = if raw_message.is_empty() {
        type_name
    } else {
        raw_message
    };
    let message = clip_cause_message(source_text);

    if type_lower.contains("storageerror") {
        let detail = if code == "database_protocol_error" {
            format!(
                "the storage process dropped the connection mid-response (it crashed or was restarting): {message}"
            )
        } else if matches!(
            code,
            "database_unavailable" | "database_timeout" | "database_busy"
        ) {
            format!(
                "the storage service was temporarily unavailable during startup ({code}): {message}"
            )
        } else {
            format!("storage startup I/O failed ({code}): {message}")
        };
        return (detail, Some(STORAGE_HINT.to_string()));
    }

    if let Some(hint) = user_hint.filter(|h| !h.is_empty()) {
        return (message, Some(hint.to_string()));
    }

    let lowered = message.to_lowercase();
    if lowered.contains("shutdown")
        || lowered.contains("shutting down")
        || lowered.contains("cannot schedule new futures")
    {
        return (
            format!("the server was shutting down or restarting: {message}"),
            Some(SHUTDOWN_HINT.to_string()),
        );
    }

    (message, None)
}

pub fn op_task_start_failure_cause(payload: &Value) -> CoreUtilsResult<Value> {
    let type_name = payload
        .get("type_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let user_hint = payload.get("user_hint").and_then(Value::as_str);

    let (detail, hint) = task_start_failure_cause(type_name, message, code, user_hint);
    let mut out = Map::new();
    out.insert("detail".into(), Value::String(detail));
    out.insert("hint".into(), hint.map_or(Value::Null, Value::String));
    Ok(Value::Object(out))
}
