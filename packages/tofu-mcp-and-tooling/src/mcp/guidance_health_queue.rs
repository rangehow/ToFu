//! MCP credential health probe contract, connector setup guidance, and queue policy helpers.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::error::RpcResult;
use crate::mcp::registry_and_config::obtain_credential_spec;
use crate::mcp::search_and_progressive::py_casefold;
use crate::mcp::types_and_transport::{py_repr_str, py_str, py_truthy};

pub const DEFAULT_CRED_FAIL_PATTERNS: &[&str] = &[
    "session expired",
    "session has expired",
    "session cookie has expired",
    "session may have expired",
    "not authenticated",
    "not logged in",
    "please login",
    "please log in",
    "authentication failed",
    "authentication required",
    "unauthorized",
    "unauthenticated",
    "token expired",
    "token has expired",
    "token is invalid",
    "invalid token",
    "invalid or expired",
    "credentials expired",
    "login required",
    "登录已过期",
    "登录已失效",
    "会话已过期",
    "请重新登录",
    "请先登录",
    "未登录",
    "未授权",
    "认证失败",
    "身份验证失败",
];

pub const STRUCTURED_EXPIRED_MARKERS: &[&str] = &[
    "\"login_required\": true",
    "\"login_required\":true",
    "'login_required': true",
];

const NOT_INSTALLED: &str = "not_installed";
const DISABLED: &str = "disabled";
const INSTALLED: &str = "installed";

const HOPE_SERVER_NAME: &str = "hope";
const HOPE_LAUNCHER: &str = "hope-mcp";
const CATALOG_SUBMISSIONS: &[&str] = &["job_clone", "job_rerun"];
const CATALOG_QUEUE_BODIES: &[&str] = &["codelab_create"];

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub fn op_health_probe_constants() -> RpcResult<Value> {
    Ok(json!({
        "default_fail_patterns": DEFAULT_CRED_FAIL_PATTERNS,
        "structured_markers": STRUCTURED_EXPIRED_MARKERS,
        "schema": {
            "fields": {
                "tool": {
                    "type": "string",
                    "required": true,
                    "doc": "A cheap READ-ONLY tool whose success depends only on the stored credential.",
                },
                "args": {
                    "type": "object",
                    "required": false,
                    "default": {},
                    "doc": "Arguments passed to the probe tool.",
                },
                "fail_patterns": {
                    "type": "array<string>",
                    "required": false,
                    "doc": "Case-insensitive substrings meaning the credential is dead. ADDED to the built-in default auth-phrase set.",
                },
            },
            "default_fail_patterns": DEFAULT_CRED_FAIL_PATTERNS,
            "structured_markers": STRUCTURED_EXPIRED_MARKERS,
        },
    }))
}

pub fn op_validate_health_probe(payload: &Value) -> RpcResult<Value> {
    let spec = payload.get("spec");
    let server = payload.get("server").and_then(Value::as_str).unwrap_or("");
    let label = py_repr_str(if server.is_empty() { "?" } else { server });
    let mut warnings: Vec<String> = Vec::new();
    let sobj = match spec {
        None | Some(Value::Null) => {
            return Ok(json!({"result": Value::Null, "warnings": warnings}))
        }
        Some(Value::Object(m)) => m,
        Some(other) => {
            warnings.push(format!(
                "[MCP] health_probe for {label} ignored: expected an object, got {}",
                py_type_name(other)
            ));
            return Ok(json!({"result": Value::Null, "warnings": warnings}));
        }
    };
    let tool = match sobj.get("tool") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
        _ => {
            warnings.push(format!(
                "[MCP] health_probe for {label} ignored: missing/invalid required \"tool\" field"
            ));
            return Ok(json!({"result": Value::Null, "warnings": warnings}));
        }
    };
    let args = match sobj.get("args") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(other) => {
            warnings.push(format!(
                "[MCP] health_probe for {label}: \"args\" is not an object ({}) — defaulting to {{}}",
                py_type_name(other)
            ));
            Map::new()
        }
    };
    let mut explicit: Vec<String> = Vec::new();
    match sobj.get("fail_patterns") {
        Some(Value::Array(arr)) => {
            for p in arr {
                if let Value::String(s) = p {
                    if !s.trim().is_empty() {
                        explicit.push(s.to_lowercase());
                    }
                }
            }
        }
        Some(other) if py_truthy(Some(other)) => {
            warnings.push(format!(
                "[MCP] health_probe for {label}: \"fail_patterns\" is not a list ({}) — ignoring",
                py_type_name(other)
            ));
        }
        _ => {}
    }
    let mut merged: Vec<String> = Vec::new();
    for p in DEFAULT_CRED_FAIL_PATTERNS
        .iter()
        .map(|s| (*s).to_owned())
        .chain(explicit)
    {
        if !merged.contains(&p) {
            merged.push(p);
        }
    }
    Ok(json!({
        "result": {"tool": tool, "args": args, "fail_patterns": merged},
        "warnings": warnings,
    }))
}

fn probe_snippet(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    for line in trimmed.lines() {
        let l = line.trim();
        if !l.is_empty() {
            return l.chars().take(200).collect();
        }
    }
    trimmed.chars().take(200).collect()
}

pub fn op_classify_probe_result(payload: &Value) -> RpcResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let spec = payload.get("spec").unwrap_or(&Value::Null);
    let low = text.to_lowercase();
    let structured_hit = match payload.get("structured_markers").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .any(|m| low.contains(m)),
        None => STRUCTURED_EXPIRED_MARKERS.iter().any(|m| low.contains(m)),
    };
    if structured_hit {
        return Ok(json!(["expired", probe_snippet(text)]));
    }
    let hit = match spec.get("fail_patterns") {
        Some(Value::Array(arr)) if !arr.is_empty() => arr
            .iter()
            .filter_map(Value::as_str)
            .any(|p| low.contains(p)),
        _ => match payload.get("default_patterns").and_then(Value::as_array) {
            Some(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|p| low.contains(p)),
            None => DEFAULT_CRED_FAIL_PATTERNS.iter().any(|p| low.contains(p)),
        },
    };
    if hit {
        Ok(json!(["expired", probe_snippet(text)]))
    } else {
        Ok(json!(["ok", ""]))
    }
}

// ── Connector Guidance ──────────────────────────────────────────────────────

fn field(entry: &Value, key: &str) -> String {
    entry.get(key).map(py_str).unwrap_or_default()
}

fn token_route(entry: &Value) -> String {
    let Some(spec) = obtain_credential_spec(entry) else {
        return String::new();
    };
    let steps = spec
        .get("obtain_steps")
        .filter(|s| py_truthy(Some(s)))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(py_str).collect::<Vec<_>>().join("; "))
        .unwrap_or_default();
    let mut route = format!("get a personal token at {}", field(spec, "obtain_url"));
    if !steps.is_empty() {
        route.push_str(&format!(" ({steps})"));
    }
    route
}

fn setup_texts(entry: &Value, state: &str) -> (String, String) {
    let name = field(entry, "name");
    let server_id = field(entry, "id");
    let route = token_route(entry);
    if state == NOT_INSTALLED {
        let prefix = if route.is_empty() {
            String::new()
        } else {
            format!("{route}, then ")
        };
        let suffix = if route.is_empty() {
            ""
        } else {
            " with that token"
        };
        return (
            format!(
                "The {name} connector (MCP catalog id '{server_id}') is not installed for this user, so its tools are unavailable."
            ),
            format!(
                "Ask the user to {prefix}install '{name}' in Settings → MCP{suffix}. Its tools appear on the next model round after installation."
            ),
        );
    }
    if state == DISABLED {
        return (
            format!("The {name} connector is installed but disabled for this user."),
            "Ask the user to enable it in Settings → MCP; its stored credentials are kept."
                .to_owned(),
        );
    }
    let tail = if route.is_empty() {
        String::new()
    } else {
        format!(" ({route}, then reinstall)")
    };
    (
        format!(
            "The {name} connector is installed, but its tools are not available in this task."
        ),
        format!(
            "Ask the user to check it in Settings → MCP, which shows a failed connection or an expired token{tail}. This task's tool settings may also exclude it."
        ),
    )
}

fn names_connector(entry: &Value, query: &str, namespace: &str) -> bool {
    if !namespace.is_empty() && namespace == field(entry, "id").to_lowercase() {
        return true;
    }
    entry
        .get("aliases")
        .and_then(Value::as_array)
        .is_some_and(|aliases| {
            aliases
                .iter()
                .any(|a| query.contains(&py_casefold(&py_str(a))))
        })
}

fn owner_states_from_config(config: &Value) -> Option<HashMap<String, &'static str>> {
    let obj = config.as_object()?;
    Some(
        obj.iter()
            .map(|(k, row)| {
                let disabled = row.is_object() && row.get("enabled") == Some(&Value::Bool(false));
                (k.clone(), if disabled { DISABLED } else { INSTALLED })
            })
            .collect(),
    )
}

fn split_url_like_urllib(url: &str) -> Option<(String, Option<String>, String)> {
    let cleaned: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = cleaned.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':') {
        let head = &rest[..i];
        if i > 0
            && head.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            scheme = head.to_ascii_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        rest = &after[end..];
        if netloc.contains('[') != netloc.contains(']') {
            return None;
        }
        if netloc.contains('[') {
            let bracketed = netloc.split_once('[')?.1.split_once(']')?.0;
            let valid = if let Some(future) = bracketed.strip_prefix('v') {
                future.split_once('.').is_some_and(|(h, t)| {
                    !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()) && !t.is_empty()
                })
            } else {
                bracketed
                    .split('%')
                    .next()
                    .is_some_and(|a| a.parse::<std::net::Ipv6Addr>().is_ok())
            };
            if !valid {
                return None;
            }
        }
    }
    let path = rest.split(['#', '?']).next().unwrap_or_default().to_owned();
    let hostinfo = netloc.rsplit('@').next().unwrap_or_default();
    let hostname = if hostinfo.contains('[') {
        let (_, after) = hostinfo.split_once('[')?;
        let (addr, _) = after.split_once(']')?;
        if addr.is_empty() {
            None
        } else {
            Some(addr.to_lowercase())
        }
    } else {
        let host = hostinfo.split(':').next().unwrap_or_default();
        if host.is_empty() {
            None
        } else {
            Some(host.to_lowercase())
        }
    };
    Some((scheme, hostname, path))
}

pub fn op_connector_named_entries(payload: &Value) -> RpcResult<Value> {
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let query = py_casefold(
        payload
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim(),
    );
    let namespace = payload
        .get("namespace")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let usable: Vec<String> = payload
        .get("usable_namespaces")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| py_str(v).trim().to_lowercase()).collect())
        .unwrap_or_default();
    let named: Vec<Value> = catalog
        .iter()
        .filter(|e| {
            !usable.contains(&field(e, "id").to_lowercase())
                && names_connector(e, &query, &namespace)
        })
        .cloned()
        .collect();
    Ok(Value::Array(named))
}

pub fn op_connector_search_evidence(payload: &Value) -> RpcResult<Value> {
    let named = payload
        .get("named")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let Some(states) = owner_states_from_config(payload.get("config").unwrap_or(&Value::Null))
    else {
        return Ok(Value::Array(Vec::new()));
    };
    let evidence: Vec<Value> = named
        .iter()
        .map(|entry| {
            let id = field(entry, "id");
            let state = states.get(&id).copied().unwrap_or(NOT_INSTALLED);
            let (message, recovery) = setup_texts(entry, state);
            json!({
                "capability": "mcp_connector",
                "namespace": id,
                "server_id": id,
                "available": false,
                "reason_code": if state == INSTALLED {
                    "mcp_connector_unavailable".to_owned()
                } else {
                    format!("mcp_connector_{state}")
                },
                "message": message,
                "recovery_hint": format!("{recovery} Do not repeat this search until the user confirms the change."),
            })
        })
        .collect();
    Ok(Value::Array(evidence))
}

pub fn op_connector_for_document_url(payload: &Value) -> RpcResult<Value> {
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let Some((scheme, Some(hostname), path)) = split_url_like_urllib(url) else {
        return Ok(Value::Null);
    };
    if !matches!(scheme.as_str(), "http" | "https") {
        return Ok(Value::Null);
    }
    let normalized = format!("https://{hostname}{path}");
    for entry in catalog {
        if let Some(prefixes) = entry.get("document_url_prefixes").and_then(Value::as_array) {
            if prefixes
                .iter()
                .filter_map(Value::as_str)
                .any(|p| normalized.starts_with(p))
            {
                return Ok(entry.clone());
            }
        }
    }
    Ok(Value::Null)
}

pub fn op_document_link_guidance(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    let Some(states) = owner_states_from_config(payload.get("config").unwrap_or(&Value::Null))
    else {
        return Ok(Value::Null);
    };
    let name = field(entry, "name");
    let server_id = field(entry, "id");
    let head = format!(
        "[{name}] {url} is a {name} document. An anonymous fetch returns only a login page; it is readable only through the user's {name} account."
    );
    let state = states.get(&server_id).copied().unwrap_or(NOT_INSTALLED);
    if state == INSTALLED {
        return Ok(Value::String(format!(
            "{head} Read it with the {name} connector tools (search_tools namespace '{server_id}') instead of fetch_url. If those tools are missing from this task, ask the user to check the connector in Settings → MCP."
        )));
    }
    let (message, recovery) = setup_texts(entry, state);
    Ok(Value::String(format!(
        "{head} {message} {recovery} Do not fetch this link again until the user confirms the change."
    )))
}

// ── Queue Policy Helpers (lib/mcp/queue_policy.py) ──────────────────────────

pub fn op_queue_policy_is_hope(payload: &Value) -> RpcResult<Value> {
    let server_name = payload
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if server_name == HOPE_SERVER_NAME {
        return Ok(Value::Bool(true));
    }
    let cfg = payload.get("config").and_then(Value::as_object);
    let mut parts: Vec<&str> = Vec::new();
    if let Some(c) = cfg {
        if let Some(cmd) = c.get("command").and_then(Value::as_str) {
            parts.push(cmd);
        }
        if let Some(args) = c.get("args").and_then(Value::as_array) {
            for a in args {
                if let Some(s) = a.as_str() {
                    parts.push(s);
                }
            }
        }
    }
    let is_hope = parts.iter().any(|p| {
        let base = p.rsplit('/').next().unwrap_or(p);
        base == HOPE_LAUNCHER
    });
    Ok(Value::Bool(is_hope))
}

pub fn op_queue_policy_classify_tool(payload: &Value) -> RpcResult<Value> {
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = payload.get("arguments").and_then(Value::as_object);
    if tool_name == "submit_job" {
        return Ok(json!({"kind": "submit_job"}));
    }
    if tool_name == "confirm_rerun" {
        let body = args
            .and_then(|a| a.get("hope_conf"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(json!({"kind": "conf_body", "body": body}));
    }
    if tool_name == "catalog_write" {
        let op = args
            .and_then(|a| a.get("operation"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let body = args.and_then(|a| a.get("body")).and_then(Value::as_object);
        if CATALOG_SUBMISSIONS.contains(&op) {
            let hc = body
                .and_then(|b| b.get("hopeConf"))
                .and_then(Value::as_str)
                .unwrap_or("");
            return Ok(json!({"kind": "conf_body", "body": hc}));
        }
        if CATALOG_QUEUE_BODIES.contains(&op) {
            let queues = match body.and_then(|b| b.get("queue")) {
                Some(v) if !v.is_null() => vec![py_str(v)],
                _ => Vec::new(),
            };
            return Ok(json!({"kind": "direct", "queues": queues, "unknown": false}));
        }
    }
    Ok(json!({"kind": "none"}))
}
