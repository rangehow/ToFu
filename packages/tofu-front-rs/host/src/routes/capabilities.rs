//! Native Rust handlers for static built-in system prompt capability previews
//! (mirrors `routes/api_v1/capabilities.py:{system_prompt_default,system_prompt_blocks}`):
//! - `GET` / `HEAD` `/api/v4/system-prompt/default`
//! - `GET` / `HEAD` `/api/v4/system-prompt/blocks`
//!
//! Both routes are pure functions of the 2 boolean query flags `(project, tools)`
//! (`cwd=''`, `is_git=False`, `model=''`, `include_date=False`, `include_environment=False`)
//! and never depend on runtime server config or per-owner state. The canonical
//! 4-case projections are embedded directly from `lib/tasks_pkg/system_prompt_base.py`.

use crate::routes::{query_param, v4_conditional_read_response, NativeRoutes};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Value};
use std::sync::OnceLock;

const SYSTEM_PROMPT_DEFAULTS_JSON: &str = include_str!("system_prompt_defaults.json");

fn defaults_doc() -> &'static Value {
    static DOC: OnceLock<Value> = OnceLock::new();
    DOC.get_or_init(|| {
        serde_json::from_str(SYSTEM_PROMPT_DEFAULTS_JSON).unwrap_or_else(|_| json!({}))
    })
}

fn parse_bool_flag(query: Option<&str>, name: &str, default: bool) -> bool {
    let Some(raw) = query_param(query, name) else {
        return default;
    };
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return default;
    }
    matches!(trimmed.as_str(), "1" | "true" | "yes" | "on")
}

pub async fn handle(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match path {
        "/api/v4/system-prompt/default" => {
            let project = parse_bool_flag(query, "project", false);
            let tools = parse_bool_flag(query, "tools", true);
            let key = format!("{}_{}", i32::from(project), i32::from(tools));
            let prompt = defaults_doc()
                .get("default")
                .and_then(Value::as_object)
                .and_then(|map| map.get(&key))
                .and_then(Value::as_str)?;
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "prompt": prompt,
                    "project": project,
                    "tools": tools,
                }),
                request_id,
            ))
        }
        "/api/v4/system-prompt/blocks" => {
            let project = parse_bool_flag(query, "project", false);
            let tools = parse_bool_flag(query, "tools", true);
            let key = format!("{}_{}", i32::from(project), i32::from(tools));
            let blocks = defaults_doc()
                .get("blocks")
                .and_then(Value::as_object)
                .and_then(|map| map.get(&key))?;
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "blocks": blocks,
                    "project": project,
                    "tools": tools,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}
