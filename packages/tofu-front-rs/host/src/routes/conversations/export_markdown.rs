//! Conversation Markdown transcript export renderer and handler.

use super::*;

// ── 5. GET /api/v4/conversations/{id}/export?format=markdown ──────────

fn export_extract_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            for part in arr {
                match part {
                    Value::Object(obj) => {
                        let ptype = obj.get("type").and_then(Value::as_str);
                        if ptype == Some("text") {
                            texts.push(
                                obj.get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            );
                        } else if ptype == Some("image_url") {
                            texts.push("[image]".to_owned());
                        }
                    }
                    Value::String(s) => texts.push(s.clone()),
                    _ => {}
                }
            }
            texts.join("\n")
        }
        other if json_val_truthy(Some(other)) => value_to_py_str(other),
        _ => String::new(),
    }
}

fn export_truncate(text: &str, max_len: usize) -> String {
    let cleaned = text.replace('\n', " ");
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > max_len {
        let prefix: String = trimmed.chars().take(max_len).collect();
        format!("{prefix}...")
    } else {
        trimmed.to_owned()
    }
}

fn export_extract_result_text(result: &Value) -> String {
    match result {
        Value::String(s) => s.clone(),
        Value::Object(obj) => {
            if let Some(v) = obj.get("text") {
                return value_to_py_str(v);
            }
            if let Some(v) = obj.get("content") {
                return value_to_py_str(v);
            }
            if let (Some(t), Some(s)) = (obj.get("title"), obj.get("snippet")) {
                return format!("{}: {}", value_to_py_str(t), value_to_py_str(s));
            }
            if let (Some(t), Some(u)) = (obj.get("title"), obj.get("url")) {
                return format!("{} — {}", value_to_py_str(t), value_to_py_str(u));
            }
            serde_json::to_string(result)
                .unwrap_or_default()
                .chars()
                .take(2000)
                .collect()
        }
        other if json_val_truthy(Some(other)) => {
            value_to_py_str(other).chars().take(2000).collect()
        }
        _ => String::new(),
    }
}

fn export_format_tool_rounds(rounds: &[Value], include_details: bool) -> String {
    if rounds.is_empty() {
        return String::new();
    }
    let mut parts = vec!["\n  Tool Calls:".to_owned()];
    for (j, rnd_val) in rounds.iter().enumerate() {
        let Some(rnd) = rnd_val.as_object() else {
            continue;
        };
        let tool_name = rnd
            .get("toolName")
            .or_else(|| rnd.get("tool_name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let status = rnd.get("status").and_then(Value::as_str).unwrap_or("done");
        let mut call_desc = format!("    {}. {tool_name}", j + 1);
        if let Some(q) = rnd
            .get("query")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            call_desc.push_str(&format!("({})", export_truncate(q, 120)));
        }
        call_desc.push_str(&format!("  [{status}]"));
        parts.push(call_desc);

        if include_details {
            if let Some(th) = rnd
                .get("thinking")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let snippet = export_truncate(th, 1500);
                parts.push(format!("       [thinking] {snippet}"));
            }
            let parsed_tool_args = rnd.get("toolArgs").and_then(|v| match v {
                Value::Object(m) => Some(m.clone()),
                Value::String(s) => serde_json::from_str::<Value>(s)
                    .ok()
                    .and_then(|parsed| parsed.as_object().cloned()),
                _ => None,
            });
            let args_map = rnd
                .get("args")
                .or_else(|| rnd.get("arguments"))
                .and_then(Value::as_object)
                .cloned()
                .or(parsed_tool_args);
            if let Some(args) = args_map {
                for (key, val) in &args {
                    let mut val_str = value_to_py_str(val);
                    if val_str.chars().count() > 500 {
                        let p: String = val_str.chars().take(500).collect();
                        val_str = format!("{p}...");
                    }
                    parts.push(format!("       {key}: {val_str}"));
                }
            }
            let mut emitted_result = false;
            if let Some(results) = rnd.get("results").or_else(|| rnd.get("result")) {
                match results {
                    Value::Array(arr) => {
                        for res in arr {
                            let res_text = export_extract_result_text(res);
                            if !res_text.is_empty() {
                                let len = res_text.chars().count();
                                let formatted = if len > 3000 {
                                    let p: String = res_text.chars().take(3000).collect();
                                    format!("{p}\n       ... [result truncated, {len} chars total]")
                                } else {
                                    res_text
                                };
                                parts.push(format!("       → {formatted}"));
                                emitted_result = true;
                            }
                        }
                    }
                    Value::String(s) if !s.is_empty() => {
                        let formatted = if s.chars().count() > 3000 {
                            let p: String = s.chars().take(3000).collect();
                            format!("{p}\n       ... [result truncated]")
                        } else {
                            s.clone()
                        };
                        parts.push(format!("       → {formatted}"));
                        emitted_result = true;
                    }
                    Value::Object(obj) if !obj.is_empty() => {
                        let res_text = export_extract_result_text(results);
                        let raw = if res_text.is_empty() {
                            serde_json::to_string(obj).unwrap_or_default()
                        } else {
                            res_text
                        };
                        if !raw.is_empty() {
                            let formatted = if raw.chars().count() > 3000 {
                                let p: String = raw.chars().take(3000).collect();
                                format!("{p}\n       ... [result truncated]")
                            } else {
                                raw
                            };
                            parts.push(format!("       → {formatted}"));
                            emitted_result = true;
                        }
                    }
                    _ => {}
                }
            }
            if !emitted_result {
                if let Some(tc) = rnd
                    .get("toolContent")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let len = tc.chars().count();
                    let formatted = if len > 3000 {
                        let p: String = tc.chars().take(3000).collect();
                        format!("{p}\n       ... [result truncated, {len} chars total]")
                    } else {
                        tc.to_owned()
                    };
                    parts.push(format!("       → {formatted}"));
                }
            }
        }
    }
    parts.join("\n")
}

pub(crate) fn render_export_markdown(
    conv_id: &str,
    messages: &[Value],
    include_tool_details: bool,
) -> String {
    let mut lines: Vec<String> = vec![
        format!("# {conv_id}"),
        String::new(),
        format!(
            "_Exported from Tofu · conversation `{conv_id}` · {} message(s)._",
            messages.len()
        ),
        String::new(),
    ];
    for (index, msg_val) in messages.iter().enumerate() {
        let Some(message) = msg_val.as_object() else {
            continue;
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let content = message.get("content").unwrap_or(&Value::Null);
        if role == "user" {
            lines.push(format!("## User Message #{}", index + 1));
            lines.push(String::new());
            let text = export_extract_text(content);
            if !text.is_empty() {
                lines.push(text);
                lines.push(String::new());
            }
            if let Some(imgs) = message
                .get("images")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                lines.push(format!("_[Contains {} image(s)]_", imgs.len()));
                lines.push(String::new());
            }
            if let Some(atts) = message.get("attachments").and_then(Value::as_array) {
                for att in atts {
                    if let Some(a) = att.as_object() {
                        lines.push(format!(
                            "_[Attachment: {} ({}, {})]_",
                            a.get("name").and_then(Value::as_str).unwrap_or("unknown"),
                            a.get("kind").and_then(Value::as_str).unwrap_or("media"),
                            a.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                        ));
                        lines.push(String::new());
                    }
                }
            }
            if let Some(pdfs) = message.get("pdfTexts").and_then(Value::as_array) {
                for pdf in pdfs {
                    let Some(p) = pdf.as_object() else {
                        continue;
                    };
                    if p.get("kind").and_then(Value::as_str) == Some("archive") {
                        lines.push(format!(
                            "_[Archive: {}]_",
                            p.get("name").and_then(Value::as_str).unwrap_or("unknown")
                        ));
                        lines.push(String::new());
                        continue;
                    }
                    let pages = p
                        .get("pages")
                        .map(value_to_py_str)
                        .unwrap_or_else(|| "?".to_owned());
                    lines.push(format!(
                        "_[PDF: {} — {pages} pages]_",
                        p.get("name").and_then(Value::as_str).unwrap_or("unknown"),
                    ));
                    lines.push(String::new());
                    if include_tool_details {
                        if let Some(pt) = p
                            .get("text")
                            .filter(|v| json_val_truthy(Some(v)))
                            .map(value_to_py_str)
                        {
                            lines.push("```text".to_owned());
                            lines.push(pt);
                            lines.push("```".to_owned());
                            lines.push(String::new());
                        }
                    }
                }
            }
        } else if role == "assistant" {
            lines.push(format!("## Assistant Response #{}", index + 1));
            lines.push(String::new());
            if json_val_truthy(Some(content)) {
                lines.push(value_to_py_str(content));
                lines.push(String::new());
            }
            if include_tool_details {
                if let Some(th) = message
                    .get("thinking")
                    .filter(|v| json_val_truthy(Some(v)))
                    .map(value_to_py_str)
                {
                    lines.push("<details><summary>Thinking</summary>".to_owned());
                    lines.push(String::new());
                    lines.push(th);
                    lines.push(String::new());
                    lines.push("</details>".to_owned());
                    lines.push(String::new());
                }
            }
            if let Some(rounds) = message
                .get("toolRounds")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                lines.push(export_format_tool_rounds(rounds, include_tool_details));
                lines.push(String::new());
            }
        } else {
            let titled = crate::routes::memory::py_title_case(role);
            lines.push(format!("## {titled} Message #{}", index + 1));
            lines.push(String::new());
            let text = export_extract_text(content);
            if !text.is_empty() {
                lines.push(text);
                lines.push(String::new());
            }
        }
        lines.push("---".to_owned());
        lines.push(String::new());
    }
    let joined = lines.join("\n");
    format!("{}\n", joined.trim_end())
}

pub(super) async fn handle_export_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.is_some_and(|p| p.has_scope("conversations")) {
        return v4_forbidden(
            method,
            "Missing required scope: conversations",
            path,
            request_id,
        );
    }
    let params = parse_query_multi(query);
    let include_details = !matches!(
        query_first(&params, "include_tool_details")
            .unwrap_or("1")
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "no"
    );
    let format_raw = query_first(&params, "format")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("text")
        .to_ascii_lowercase();
    if format_raw != "text" && format_raw != "markdown" {
        return v4_bad_request(
            method,
            "format must be one of text, markdown",
            path,
            request_id,
        );
    }
    if format_raw == "text" {
        return match reference_export::render(routes, user_id, conv_id, include_details).await {
            Ok(Some(text)) => {
                v4_conditional_read_response(method, headers, &json!({"text": text}), request_id)
            }
            Ok(None) => v4_not_found(method, "Conversation not found", path, request_id),
            Err(err) if err.code == "database_conflict" => v4_conflict(
                method,
                "conversation_changed_during_export",
                path,
                request_id,
            ),
            Err(err) => v4_storage_problem(method, &err, path, request_id, false),
        };
    }
    let document = match get_document(routes, conv_id, user_id, 0, None).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return v4_not_found(method, "Conversation not found", path, request_id);
        }
        Err(err) if err.code == "database_conflict" => {
            return v4_conflict(
                method,
                "conversation_changed_during_export",
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, true),
    };
    let messages = document
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let md = render_export_markdown(conv_id, &messages, include_details);
    let bytes = md.into_bytes();
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        full_body(Bytes::new())
    } else {
        full_body(Bytes::from(bytes))
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    resp.headers_mut().insert(
        http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{conv_id}.md\"")) {
        resp.headers_mut()
            .insert(http::header::CONTENT_DISPOSITION, cd);
    }
    if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(http::header::CONTENT_LENGTH, cl);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::sync::Arc;

    struct ExportStore;

    impl ApiStoragePort for ExportStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => Ok(json!({
                    "metadata": { "id": "conv-md-1" },
                    "messages": [
                        { "role": "user", "content": "Private transcript line" }
                    ],
                    "message_page": { "start": 0, "end": 1, "total_count": 1 },
                })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn export_markdown_sets_no_store_and_nosniff() {
        let routes = NativeRoutes::with_store(Arc::new(ExportStore));
        let auth = AuthContext {
            key_id: "k-1".to_owned(),
            name: "user-1".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        };
        let resp = handle_export_conversation(
            &routes,
            "conv-md-1",
            &Method::GET,
            "/api/v4/conversations/conv-md-1/export",
            Some("format=markdown"),
            &HeaderMap::new(),
            Some(&auth),
            "req-export-md",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/markdown; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            resp.headers()
                .get(http::header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
    }
}
