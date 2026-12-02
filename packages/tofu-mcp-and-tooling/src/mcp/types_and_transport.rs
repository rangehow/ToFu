//! MCP tool naming, transport classification/redaction/templating, declarations,
//! bounded documents, live schema projection, and content/image extraction.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};

pub const MCP_TOOL_PREFIX: &str = "mcp__";
pub const MCP_TOOL_SEP: &str = "__";
pub const PROVIDER_TOOL_NAME_MAX: usize = 64;
const NAME_DIGEST_CHARS: usize = 8;

pub const STDIO: &str = "stdio";
pub const SSE: &str = "sse";
pub const STREAMABLE_HTTP: &str = "streamable-http";

const PUBLIC_CONFIG_FIELDS: &[&str] = &[
    "command",
    "args",
    "transport",
    "enabled",
    "description",
    "timeout",
];
const TRANSFORMED_CONFIG_FIELDS: &[&str] = &["url", "headers"];
const SECRET_CONFIG_FIELDS: &[&str] = &["env"];

const MAX_DECLARATION_BYTES: usize = 256 * 1024;
const MAX_DECLARATIONS: usize = 128;
const MCP_MAX_DOCUMENT_BYTES: usize = 256 * 1024;
const MCP_MAX_DOCUMENT_NODES: usize = 8192;
const MCP_MAX_DOCUMENT_DEPTH: usize = 32;

const MAX_MCP_CONTENT_BLOCKS: usize = 1024;
const MAX_MCP_IMAGES_PER_TURN: usize = 20;
const MAX_MCP_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_MCP_IMAGE_TOTAL_BYTES: usize = 40 * 1024 * 1024;

fn unsafe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_-]").expect("static regex"))
}

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("static regex"))
}

fn url_in_text_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"https?://[^\s'"<>\\]+"#).expect("static regex"))
}

pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn py_repr_str(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn prefix_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn name_digest(tool_name: &str) -> String {
    let hex_str = hex::encode(Sha256::digest(tool_name.as_bytes()));
    hex_str[..NAME_DIGEST_CHARS].to_owned()
}

fn with_digest(head: &str, tool_part: &str, raw_tool_name: &str) -> String {
    let room =
        PROVIDER_TOOL_NAME_MAX as i64 - head.chars().count() as i64 - NAME_DIGEST_CHARS as i64 - 1;
    let keep = room.max(1) as usize;
    format!(
        "{head}{}_{}",
        prefix_chars(tool_part, keep),
        name_digest(raw_tool_name)
    )
}

pub fn make_namespaced_name(server_name: &str, tool_name: &str) -> String {
    let raw = tool_name;
    let prefix = format!("{server_name}_");
    let tool = match tool_name.strip_prefix(&prefix) {
        Some(rest) if !rest.is_empty() => rest,
        _ => tool_name,
    };
    let head = format!("{MCP_TOOL_PREFIX}{server_name}{MCP_TOOL_SEP}");
    let tool_part = unsafe_name_re().replace_all(tool, "_").into_owned();
    if head.chars().count() + tool_part.chars().count() > PROVIDER_TOOL_NAME_MAX {
        return with_digest(&head, &tool_part, raw);
    }
    head + &tool_part
}

pub fn namespaced_tool_names(server_name: &str, tool_names: &[String]) -> BTreeMap<String, String> {
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let mut owners: Vec<(String, Vec<String>)> = Vec::new();
    for raw in tool_names {
        if names.contains_key(raw) {
            continue;
        }
        let ns = make_namespaced_name(server_name, raw);
        names.insert(raw.clone(), ns.clone());
        if let Some((_, list)) = owners.iter_mut().find(|(n, _)| *n == ns) {
            list.push(raw.clone());
        } else {
            owners.push((ns, vec![raw.clone()]));
        }
    }
    let head = format!("{MCP_TOOL_PREFIX}{server_name}{MCP_TOOL_SEP}");
    for (ns, raws) in owners {
        if raws.len() < 2 {
            continue;
        }
        for raw in raws {
            if ns != format!("{head}{raw}") {
                let tail = &ns[head.len()..];
                names.insert(raw.clone(), with_digest(&head, tail, &raw));
            }
        }
    }
    names
}

pub fn parse_namespaced_name(namespaced: &str) -> Option<(String, String)> {
    let rest = namespaced.strip_prefix(MCP_TOOL_PREFIX)?;
    let (server, tool) = rest.split_once(MCP_TOOL_SEP)?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

pub fn normalize_transport(cfg: &Value) -> String {
    let raw = match cfg.get("transport") {
        Some(Value::String(s)) if !s.is_empty() => s.trim().to_lowercase(),
        Some(v) if py_truthy(Some(v)) => py_str(v).trim().to_lowercase(),
        _ => STDIO.to_owned(),
    };
    match raw.as_str() {
        "http" | "https" | "streamable_http" | "streamablehttp" => STREAMABLE_HTTP.to_owned(),
        _ => raw,
    }
}

pub fn is_stdio(cfg: &Value) -> bool {
    !matches!(normalize_transport(cfg).as_str(), SSE | STREAMABLE_HTTP)
}

pub fn redact_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    if query.is_empty() {
        return base.to_owned();
    }
    let parts: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            None => pair.to_owned(),
            Some((k, v)) => {
                let stripped = v.trim();
                let is_whole_placeholder = placeholder_re()
                    .find(stripped)
                    .is_some_and(|m| m.start() == 0 && m.end() == stripped.len());
                if is_whole_placeholder {
                    format!("{k}={v}")
                } else if v.is_empty() {
                    format!("{k}=")
                } else {
                    format!("{k}=***")
                }
            }
        })
        .collect();
    format!("{base}?{}", parts.join("&"))
}

pub fn scrub_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    url_in_text_re()
        .replace_all(text, |caps: &Captures| redact_url(&caps[0]))
        .into_owned()
}

fn mask_literal(value: &str) -> String {
    let mut out = String::new();
    let mut last = 0;
    for caps in placeholder_re().captures_iter(value) {
        let whole = caps.get(0).expect("match");
        let before = &value[last..whole.start()];
        if !before.is_empty() {
            if before.chars().count() <= 8 && before.contains(' ') {
                out.push_str(before);
            } else {
                out.push_str("***");
            }
        }
        out.push_str(&format!("${{{}}}", &caps[1]));
        last = whole.end();
    }
    let tail = &value[last..];
    if !tail.is_empty() {
        if tail.chars().count() <= 8 && tail.contains(' ') {
            out.push_str(tail);
        } else {
            out.push_str("***");
        }
    }
    out
}

pub fn redact_config(cfg: &Value) -> (Map<String, Value>, Vec<String>) {
    let empty = Map::new();
    let src = cfg.as_object().unwrap_or(&empty);
    let mut out = Map::new();
    let mut unknown = Vec::new();
    for (k, v) in src {
        if PUBLIC_CONFIG_FIELDS.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        } else if !SECRET_CONFIG_FIELDS.contains(&k.as_str())
            && !TRANSFORMED_CONFIG_FIELDS.contains(&k.as_str())
        {
            unknown.push(k.clone());
        }
    }
    unknown.sort();
    if let Some(headers) = src
        .get("headers")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        let masked: Map<String, Value> = headers
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(mask_literal(&py_str(v)))))
            .collect();
        out.insert("headers".to_owned(), Value::Object(masked));
    }
    if let Some(url) = src.get("url").filter(|u| py_truthy(Some(u))) {
        out.insert("url".to_owned(), Value::String(redact_url(&py_str(url))));
    }
    (out, unknown)
}

pub fn header_env_keys(cfg: &Value) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    if let Some(headers) = cfg.get("headers").and_then(Value::as_object) {
        for raw in headers.values() {
            for cap in placeholder_re().captures_iter(&py_str(raw)) {
                keys.push(cap[1].to_owned());
            }
        }
    }
    if let Some(url) = cfg.get("url").filter(|u| py_truthy(Some(u))) {
        for cap in placeholder_re().captures_iter(&py_str(url)) {
            keys.push(cap[1].to_owned());
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

// ── RPC Ops: Names & Transport ──────────────────────────────────────────────

pub fn op_make_namespaced_name(payload: &Value) -> RpcResult<Value> {
    let server = payload
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(make_namespaced_name(server, tool)))
}

pub fn op_namespaced_tool_names(payload: &Value) -> RpcResult<Value> {
    let server = payload
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tools: Vec<String> = payload
        .get("tool_names")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let map = namespaced_tool_names(server, &tools);
    let mut out = Map::new();
    for (k, v) in map {
        out.insert(k, Value::String(v));
    }
    Ok(Value::Object(out))
}

pub fn op_parse_namespaced_name(payload: &Value) -> RpcResult<Value> {
    let ns = payload
        .get("namespaced")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(match parse_namespaced_name(ns) {
        Some((s, t)) => json!([s, t]),
        None => Value::Null,
    })
}

pub fn op_normalize_transport(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    Ok(Value::String(normalize_transport(cfg)))
}

pub fn op_is_stdio(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    Ok(Value::Bool(is_stdio(cfg)))
}

pub fn op_stdio_command(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    if !is_stdio(cfg) {
        return Ok(Value::String(String::new()));
    }
    Ok(cfg
        .get("command")
        .cloned()
        .unwrap_or(Value::String(String::new())))
}

pub fn op_redact_url(payload: &Value) -> RpcResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(redact_url(url)))
}

pub fn op_scrub_text(payload: &Value) -> RpcResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(scrub_text(text)))
}

pub fn op_redact_config(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    let (out, unknown) = redact_config(cfg);
    Ok(json!({"config": out, "unknown": unknown}))
}

pub fn op_header_env_keys(payload: &Value) -> RpcResult<Value> {
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    Ok(json!(header_env_keys(cfg)))
}

pub fn op_resolve_template_string(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let env = payload.get("env").and_then(Value::as_object);
    let server_name = payload
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let what = payload
        .get("what")
        .and_then(Value::as_str)
        .unwrap_or("endpoint URL");
    let mut missing: Vec<String> = Vec::new();
    let out = placeholder_re()
        .replace_all(raw, |caps: &Captures| {
            let var = &caps[1];
            let val = env
                .and_then(|m| m.get(var))
                .filter(|v| py_truthy(Some(v)))
                .map(py_str)
                .unwrap_or_default();
            if val.trim().is_empty() {
                missing.push(var.to_owned());
                String::new()
            } else {
                val
            }
        })
        .into_owned();
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        return Err(RpcError::value_error(format!(
            "MCP server {}: {what} credential(s) not set: {}. Add the value in Settings → MCP so it is stored in the server's env block.",
            py_repr_str(server_name),
            missing.join(", ")
        )));
    }
    Ok(Value::String(out))
}

// ── Declarations (lib/mcp/declarations.py) ──────────────────────────────────

pub fn op_validate_declarations(payload: &Value) -> RpcResult<Value> {
    let err = |msg: &str| RpcError::custom("MCPDeclarationError", msg);
    let defs_val = payload.get("definitions").unwrap_or(&Value::Null);
    let Some(defs) = defs_val.as_array() else {
        return Err(err("MCP declaration count exceeds the bounded slot"));
    };
    if defs.len() > MAX_DECLARATIONS {
        return Err(err("MCP declaration count exceeds the bounded slot"));
    }
    let mut names: HashSet<String> = HashSet::new();
    for tool in defs {
        let Some(tobj) = tool.as_object() else {
            return Err(err("Malformed or duplicate MCP declaration"));
        };
        if tobj.get("type").and_then(Value::as_str) != Some("function") {
            return Err(err("Malformed or duplicate MCP declaration"));
        }
        let Some(name) = tobj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
        else {
            return Err(err("Malformed or duplicate MCP declaration"));
        };
        if !name.starts_with(MCP_TOOL_PREFIX) || !names.insert(name.to_owned()) {
            return Err(err("Malformed or duplicate MCP declaration"));
        }
    }
    let Ok(encoded) = serde_json::to_string(defs) else {
        return Err(err("MCP declarations are not JSON"));
    };
    if encoded.len() > MAX_DECLARATION_BYTES {
        return Err(err("MCP declaration bytes exceed the bounded slot"));
    }
    Ok(Value::Array(defs.clone()))
}

// ── Bounded Documents (lib/mcp/documents.py) ────────────────────────────────

fn visit_doc_value(
    item: &Value,
    depth: usize,
    max_bytes: usize,
    nodes: &mut usize,
    string_bytes: &mut usize,
) -> RpcResult<()> {
    let doc_err = |msg: &str| RpcError::custom("MCPDocumentError", msg);
    *nodes += 1;
    if *nodes > MCP_MAX_DOCUMENT_NODES || depth > MCP_MAX_DOCUMENT_DEPTH {
        return Err(doc_err("MCP document exceeds its structure limit"));
    }
    match item {
        Value::String(s) => {
            if s.chars().count() > max_bytes || s.len() > max_bytes {
                return Err(doc_err("MCP document exceeds its byte limit"));
            }
            *string_bytes += s.len();
        }
        Value::Object(map) => {
            for (k, v) in map {
                visit_doc_value(
                    &Value::String(k.clone()),
                    depth + 1,
                    max_bytes,
                    nodes,
                    string_bytes,
                )?;
                visit_doc_value(v, depth + 1, max_bytes, nodes, string_bytes)?;
            }
        }
        Value::Array(arr) => {
            for child in arr {
                visit_doc_value(child, depth + 1, max_bytes, nodes, string_bytes)?;
            }
        }
        Value::Null | Value::Bool(_) => {
            *string_bytes += 5;
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let bits = (64 - i.unsigned_abs().leading_zeros()) as usize;
                *string_bytes += bits * 30103 / 100000 + 2;
            } else if let Some(u) = n.as_u64() {
                let bits = (64 - u.leading_zeros()) as usize;
                *string_bytes += bits * 30103 / 100000 + 2;
            } else if n.as_f64().is_some_and(f64::is_finite) {
                *string_bytes += 24;
            } else {
                return Err(doc_err("MCP document contains a non-JSON value"));
            }
        }
    }
    if *string_bytes > max_bytes {
        return Err(doc_err("MCP document exceeds its byte limit"));
    }
    Ok(())
}

/// Python `json.dumps(..., ensure_ascii=False, sort_keys=True)` (default `(", ", ": ")`).
fn py_json_dumps_sorted(v: &Value, compact: bool) -> String {
    let mut out = String::new();
    write_py_json(v, compact, &mut out);
    out
}

pub fn write_py_json(v: &Value, compact: bool, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(if compact { "," } else { ", " });
                }
                write_py_json(item, compact, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push_str(if compact { "," } else { ", " });
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned()));
                out.push_str(if compact { ":" } else { ": " });
                write_py_json(&map[*k], compact, out);
            }
            out.push('}');
        }
    }
}

pub fn op_encode_document(payload: &Value) -> RpcResult<Value> {
    let doc_err = |msg: &str| RpcError::custom("MCPDocumentError", msg);
    let value = payload.get("value").unwrap_or(&Value::Null);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(MCP_MAX_DOCUMENT_BYTES);
    let mut nodes = 0usize;
    let mut string_bytes = 0usize;
    visit_doc_value(value, 0, max_bytes, &mut nodes, &mut string_bytes)?;
    let text = py_json_dumps_sorted(value, false);
    if text.len() > max_bytes {
        return Err(doc_err("MCP document exceeds its byte limit"));
    }
    Ok(Value::String(text))
}

pub fn op_decode_document(payload: &Value) -> RpcResult<Value> {
    let doc_err = |msg: &str| RpcError::custom("MCPDocumentError", msg);
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    if raw.chars().count() > MCP_MAX_DOCUMENT_BYTES || raw.len() > MCP_MAX_DOCUMENT_BYTES {
        return Err(doc_err("MCP document exceeds its byte limit"));
    }
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Err(doc_err("MCP tool did not return a complete JSON document"));
    };
    let mut nodes = 0usize;
    let mut string_bytes = 0usize;
    visit_doc_value(
        &val,
        0,
        MCP_MAX_DOCUMENT_BYTES,
        &mut nodes,
        &mut string_bytes,
    )?;
    let encoded = py_json_dumps_sorted(&val, false);
    if encoded.len() > MCP_MAX_DOCUMENT_BYTES {
        return Err(doc_err("MCP document exceeds its byte limit"));
    }
    Ok(val)
}

// ── Live Schema Projection (lib/mcp/live_schemas.py) ────────────────────────

pub fn op_project_live_schemas(payload: &Value) -> RpcResult<Value> {
    let catalog = payload
        .get("catalog")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let documents = payload
        .get("documents")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let live_by_name = payload
        .get("live_by_name")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut projected: Option<Vec<Value>> = None;
    let mut refreshed_docs: Option<Map<String, Value>> = None;

    for (index, tool) in catalog.iter().enumerate() {
        let Some(tobj) = tool.as_object() else {
            continue;
        };
        let Some(function) = tobj.get("function").and_then(Value::as_object) else {
            continue;
        };
        let name = function.get("name").and_then(Value::as_str).unwrap_or("");
        if !name.starts_with(MCP_TOOL_PREFIX) {
            continue;
        }
        let Some(live) = live_by_name
            .get(name)
            .and_then(Value::as_object)
            .and_then(|info| info.get("openai_def"))
            .and_then(Value::as_object)
            .and_then(|od| od.get("function"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let parameters = live.get("parameters").cloned().unwrap_or(Value::Null);
        let description = live
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let cur_params = function.get("parameters").unwrap_or(&Value::Null);
        let cur_desc = function
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        if cur_params == &parameters && cur_desc == description {
            continue;
        }
        let proj = projected.get_or_insert_with(|| catalog.clone());
        let rdocs = refreshed_docs.get_or_insert_with(|| documents.clone());
        let mut new_fn = function.clone();
        new_fn.insert("description".to_owned(), Value::String(description.clone()));
        new_fn.insert("parameters".to_owned(), parameters.clone());
        let mut new_tool = tobj.clone();
        new_tool.insert("function".to_owned(), Value::Object(new_fn));
        proj[index] = Value::Object(new_tool);

        if let Some(doc_obj) = documents.get(name).and_then(Value::as_object) {
            let mut new_doc = doc_obj.clone();
            let trimmed = description.trim().to_owned();
            new_doc.insert("summary".to_owned(), Value::String(trimmed.clone()));
            new_doc.insert("help".to_owned(), Value::String(trimmed));
            new_doc.insert("arguments_schema".to_owned(), parameters);
            rdocs.insert(name.to_owned(), Value::Object(new_doc));
        }
    }

    match (projected, refreshed_docs) {
        (Some(p), Some(d)) => Ok(json!({"changed": true, "catalog": p, "documents": d})),
        _ => Ok(json!({"changed": false})),
    }
}

// ── Result Content & Images (lib/mcp/result_content.py) ─────────────────────

fn safe_field_text(val: Option<&Value>, default: &str) -> String {
    match val {
        Some(Value::String(s)) => prefix_chars(s, 2048),
        _ => default.to_owned(),
    }
}

pub fn op_bounded_content_blocks(payload: &Value) -> RpcResult<Value> {
    let content = payload
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(16 * 1024 * 1024);
    let total_len = payload
        .get("total_len")
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    let mut blocks: Vec<Value> = Vec::new();
    let mut used: usize = 0;
    let mut loss: Option<&'static str> = None;

    for (ordinal, block) in content.iter().enumerate() {
        if ordinal >= MAX_MCP_CONTENT_BLOCKS {
            loss = Some("content_block_limit");
            let omitted = total_len.map(|n| n.saturating_sub(ordinal));
            blocks.push(json!({
                "type": "unavailable",
                "reason": "content_block_limit",
                "status": "unavailable",
                "sourceOrdinal": ordinal,
                "omittedCount": omitted,
            }));
            break;
        }
        let bobj = block.as_object();
        let kind = safe_field_text(bobj.and_then(|m| m.get("type")), "unknown");
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::String(kind.clone()));
        if kind == "image" {
            for key in ["data", "mimeType", "mime_type", "caption"] {
                if let Some(Value::String(s)) = bobj.and_then(|m| m.get(key)) {
                    let v = if key == "data" {
                        s.clone()
                    } else {
                        prefix_chars(s, 2048)
                    };
                    entry.insert(key.to_owned(), Value::String(v));
                }
            }
        }
        let resource = if kind == "resource" {
            bobj.and_then(|m| m.get("resource"))
                .and_then(Value::as_object)
        } else {
            bobj
        };
        if let Some(Value::String(text)) = resource.and_then(|r| r.get("text")) {
            let rem = max_bytes.saturating_sub(used);
            if text.chars().count() > rem || text.len() > rem {
                loss = Some("document_retention_limit");
                entry.insert("status".to_owned(), Value::String("unavailable".to_owned()));
                entry.insert(
                    "reason".to_owned(),
                    Value::String("document_retention_limit".to_owned()),
                );
                entry.insert(
                    "text".to_owned(),
                    Value::String("[content unavailable: document retention limit]".to_owned()),
                );
            } else {
                used += text.len() + 1;
                entry.insert("text".to_owned(), Value::String(text.clone()));
            }
        }
        let uri = safe_field_text(resource.and_then(|r| r.get("uri")), "");
        if !uri.is_empty() {
            entry.insert("uri".to_owned(), Value::String(uri));
        }
        if kind == "resource" {
            let mut res_entry = Map::new();
            for k in ["text", "uri"] {
                if let Some(v) = entry.remove(k) {
                    res_entry.insert(k.to_owned(), v);
                }
            }
            if resource
                .and_then(|r| r.get("blob"))
                .is_some_and(|v| !v.is_null())
            {
                res_entry.insert("blob".to_owned(), Value::Bool(true));
            }
            entry.insert("resource".to_owned(), Value::Object(res_entry));
        }
        blocks.push(Value::Object(entry));
    }
    Ok(json!({"blocks": blocks, "loss": loss}))
}

pub fn op_extract_image_contents(payload: &Value) -> RpcResult<Value> {
    let content = payload
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let max_single_b64 = 4 * MAX_MCP_IMAGE_BYTES.div_ceil(3);
    let max_total_b64 = 4 * MAX_MCP_IMAGE_TOTAL_BYTES.div_ceil(3);
    let mut images: Vec<Value> = Vec::new();
    let mut total: usize = 0;

    for (ordinal, block) in content.iter().enumerate() {
        if ordinal >= MAX_MCP_CONTENT_BLOCKS {
            images.push(json!({
                "status": "unavailable",
                "reason": "content_block_limit",
                "sourceOrdinal": ordinal,
                "mimeType": "",
            }));
            break;
        }
        let bobj = block.as_object();
        if safe_field_text(bobj.and_then(|m| m.get("type")), "").to_lowercase() != "image" {
            continue;
        }
        let data = bobj.and_then(|m| m.get("data")).and_then(Value::as_str);
        let raw_mime = bobj.and_then(|m| {
            m.get("mimeType")
                .filter(|v| py_truthy(Some(v)))
                .or_else(|| m.get("mime_type"))
        });
        let mut mime = safe_field_text(raw_mime, "")
            .to_lowercase()
            .trim()
            .to_owned();
        if mime == "image/jpg" {
            mime = "image/jpeg".to_owned();
        }
        let mut item = Map::new();
        item.insert("mimeType".to_owned(), Value::String(mime.clone()));
        item.insert("sourceOrdinal".to_owned(), json!(ordinal));
        if let Some(Value::String(cap)) = bobj.and_then(|m| m.get("caption")) {
            item.insert("caption".to_owned(), Value::String(prefix_chars(cap, 2048)));
        }
        if images.len() >= MAX_MCP_IMAGES_PER_TURN {
            item.insert("status".to_owned(), Value::String("unavailable".to_owned()));
            item.insert(
                "reason".to_owned(),
                Value::String("image_count_limit".to_owned()),
            );
            item.insert("aggregate".to_owned(), Value::Bool(true));
            images.push(Value::Object(item));
            break;
        }
        let allowed = matches!(
            mime.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp"
        );
        let reason: Option<&str> = if !allowed {
            Some("unsupported_mime")
        } else if data.map(str::is_empty).unwrap_or(true) {
            Some("invalid_base64")
        } else {
            let dlen = data.unwrap().chars().count();
            if dlen > max_single_b64 {
                Some("image_byte_limit")
            } else if total + dlen > max_total_b64 {
                Some("image_total_byte_limit")
            } else {
                None
            }
        };
        if let Some(r) = reason {
            item.insert("status".to_owned(), Value::String("unavailable".to_owned()));
            item.insert("reason".to_owned(), Value::String(r.to_owned()));
        } else {
            let d = data.unwrap();
            item.insert("data".to_owned(), Value::String(d.to_owned()));
            total += d.chars().count();
        }
        images.push(Value::Object(item));
    }
    Ok(Value::Array(images))
}
