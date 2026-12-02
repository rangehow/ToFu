//! MCP project/document display name LRU cache (`lib/mcp/project_names.py`),
//! client error classification & formatting (`lib/mcp/client/_errors.py`),
//! and launcher install / vendoring helpers (`lib/mcp/client/_install.py`, `_vendor.py`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Value};
use url::Url;

use crate::error::RpcResult;
use crate::mcp::types_and_transport::{py_repr_str, py_truthy, scrub_text};

const MAX_LABEL_CHARS: usize = 512;
const MAX_INGEST_CHARS: usize = 65536;
const MAX_INGEST_NODES: usize = 256;
const MAX_INGEST_DEPTH: usize = 8;
const DEFAULT_OVERLEAF_BASE: &str = "https://www.overleaf.com";

const MCP_CONNECTION_CLOSED: i64 = -32000;
const MCP_REQUEST_TIMEOUT: i64 = -32001;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

const VENDOR_EXCLUDE_DIRS: &[&str] = &[
    ".git",
    "__pycache__",
    ".pytest_cache",
    ".ruff_cache",
    "build",
    "dist",
    ".tofu",
    ".tofu_trash",
    ".chatui",
    ".oa-skills-ref",
    ".venv",
    "venv",
];

fn overleaf_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(https?://[^\s/]+)/project/([0-9a-f]{24})").expect("static"))
}

fn km_full_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(https?://[^\s/]+)/(?:collabpage|page)/(\d{6,15})").expect("static")
    })
}

fn km_doc_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/(?:collabpage|page)/(\d{6,15})").expect("static"))
}

fn pid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{24}$").expect("static"))
}

fn doc_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d{6,15}$").expect("static"))
}

fn create_pid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"project_id:\s*([0-9a-f]{24})").expect("static"))
}

fn create_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]\n]{1,80})\]").expect("static"))
}

fn status_summary_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)(?:project|name)\s*:\s*(.{1,120}?)\s*[\[(]([0-9a-f]{24})[\])]")
            .expect("static")
    })
}

fn exact_pin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*([A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?)\s*(?:\[[^\]]*\])?\s*===?\s*[^\s,*]+\s*$")
            .expect("static")
    })
}

fn norm_pkg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-_.]+").expect("static"))
}

// ── Owner-scoped Display Name LRU Cache ─────────────────────────────────────

#[derive(Default)]
pub struct DisplayNameCache {
    entries: IndexMap<(i64, String, String), String>,
}

impl DisplayNameCache {
    pub fn read(&mut self, owner: i64, kind: &str, id: &str) -> String {
        let key = (owner, kind.to_owned(), id.to_owned());
        if let Some(val) = self.entries.shift_remove(&key) {
            if !val.is_empty() {
                self.entries.insert(key, val.clone());
                return val;
            }
            self.entries.insert(key, val);
        }
        String::new()
    }

    pub fn write(&mut self, owner: i64, kind: &str, id: &str, value: String, cap: usize) -> bool {
        let key = (owner, kind.to_owned(), id.to_owned());
        let prev = self.entries.shift_remove(&key);
        let changed = prev.as_deref() != Some(value.as_str());
        self.entries.insert(key, value);
        let limit = cap.max(1);
        while self.entries.len() > limit {
            self.entries.shift_remove_index(0);
        }
        changed
    }

    pub fn clear(&mut self, owner: Option<i64>) {
        match owner {
            None => self.entries.clear(),
            Some(uid) => self.entries.retain(|k, _| k.0 != uid),
        }
    }
}

fn norm_project_id(val: Option<&Value>) -> String {
    let Some(Value::String(s)) = val else {
        return String::new();
    };
    if s.chars().count() > 64 {
        return String::new();
    }
    let lowered = s.trim().to_lowercase();
    if pid_re().is_match(&lowered) {
        lowered
    } else {
        String::new()
    }
}

fn norm_doc_id(val: Option<&Value>) -> String {
    let raw = match val {
        Some(Value::Number(n)) if !n.is_f64() => {
            let Some(i) = n.as_i64() else {
                return String::new();
            };
            if !(100_000..=999_999_999_999_999).contains(&i) {
                return String::new();
            }
            i.to_string()
        }
        Some(Value::String(s)) => {
            if s.chars().count() > 32 {
                return String::new();
            }
            s.trim().to_owned()
        }
        _ => return String::new(),
    };
    if doc_id_re().is_match(&raw) {
        raw
    } else {
        String::new()
    }
}

fn extract_doc_id(val: Option<&Value>) -> String {
    match val {
        Some(Value::Number(_)) => norm_doc_id(val),
        Some(Value::String(s)) => {
            if s.chars().count() > 2048 {
                return String::new();
            }
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return String::new();
            }
            if let Some(caps) = km_doc_url_re().captures(trimmed) {
                return caps[1].to_owned();
            }
            if doc_id_re().is_match(trimmed) {
                return trimmed.to_owned();
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub fn safe_base(value: &str) -> String {
    if value.chars().count() > 512
        || value
            .chars()
            .any(|c| matches!(c, '<' | '>' | '"' | '\\' | '\'' | '`' | '%'))
    {
        return String::new();
    }
    let Ok(parsed) = Url::parse(value) else {
        return String::new();
    };
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return String::new();
    }
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    if host.is_empty() {
        return String::new();
    }
    value.to_owned()
}

fn try_json(text: &str) -> Option<Value> {
    let mut s = text.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with("```") {
        s = s.trim_matches('`');
        if let Some(nl) = s.find('\n') {
            s = &s[nl + 1..];
        }
    }
    if !(s.starts_with('{') || s.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(s).ok()
}

fn set_project_name_inner(
    cache: &mut DisplayNameCache,
    owner: i64,
    pid_val: Option<&Value>,
    name_val: Option<&Value>,
    cap: usize,
) -> bool {
    let pid = norm_project_id(pid_val);
    let label = match name_val {
        Some(Value::String(s)) => s
            .chars()
            .take(MAX_LABEL_CHARS)
            .collect::<String>()
            .trim()
            .to_owned(),
        _ => String::new(),
    };
    if pid.is_empty() || label.is_empty() {
        return false;
    }
    let before = cache.read(owner, "project_name", &pid);
    cache.write(owner, "project_name", &pid, label.clone(), cap);
    before != label
}

fn set_doc_title_inner(
    cache: &mut DisplayNameCache,
    owner: i64,
    cid_val: Option<&Value>,
    title_val: Option<&Value>,
    cap: usize,
) -> bool {
    let cid = norm_doc_id(cid_val);
    let label = match title_val {
        Some(Value::String(s)) => s
            .chars()
            .take(MAX_LABEL_CHARS)
            .collect::<String>()
            .trim()
            .to_owned(),
        _ => String::new(),
    };
    if cid.is_empty() || label.is_empty() {
        return false;
    }
    let before = cache.read(owner, "doc_title", &cid);
    cache.write(owner, "doc_title", &cid, label.clone(), cap);
    before != label
}

fn ingest_obj(
    cache: &mut DisplayNameCache,
    obj: &Value,
    owner: i64,
    allow_projects: bool,
    allow_docs: bool,
    cap: usize,
) -> usize {
    let mut added = 0usize;
    let mut visited = 0usize;
    let mut stack: Vec<(&Value, usize)> = vec![(obj, 0)];
    while let Some((val, depth)) = stack.pop() {
        if visited >= MAX_INGEST_NODES {
            break;
        }
        visited += 1;
        match val {
            Value::Object(map) => {
                if allow_projects {
                    let pid = map
                        .get("id")
                        .filter(|v| py_truthy(Some(v)))
                        .or_else(|| map.get("project_id"));
                    let name = map
                        .get("name")
                        .filter(|v| py_truthy(Some(v)))
                        .or_else(|| map.get("project_name").filter(|v| py_truthy(Some(v))))
                        .or_else(|| map.get("title"));
                    if set_project_name_inner(cache, owner, pid, name, cap) {
                        added += 1;
                    }
                }
                if allow_docs {
                    let cid = map
                        .get("contentId")
                        .filter(|v| py_truthy(Some(v)))
                        .or_else(|| map.get("content_id"));
                    let title = map
                        .get("contentTitle")
                        .filter(|v| py_truthy(Some(v)))
                        .or_else(|| map.get("title"));
                    if set_doc_title_inner(cache, owner, cid, title, cap) {
                        added += 1;
                    }
                }
                if depth < MAX_INGEST_DEPTH {
                    for child in map.values().rev() {
                        stack.push((child, depth + 1));
                    }
                }
            }
            Value::Array(arr) if depth < MAX_INGEST_DEPTH => {
                for child in arr.iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
            _ => {}
        }
    }
    added
}

pub fn op_names_get_project_name(
    cache: &mut DisplayNameCache,
    payload: &Value,
) -> RpcResult<Value> {
    let Some(owner) = payload.get("owner").and_then(Value::as_i64) else {
        return Ok(Value::String(String::new()));
    };
    let pid = norm_project_id(payload.get("project_id"));
    if pid.is_empty() {
        return Ok(Value::String(String::new()));
    }
    Ok(Value::String(cache.read(owner, "project_name", &pid)))
}

pub fn op_names_set_project_name(
    cache: &mut DisplayNameCache,
    payload: &Value,
) -> RpcResult<Value> {
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let cap = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(2000) as usize;
    set_project_name_inner(
        cache,
        owner,
        payload.get("project_id"),
        payload.get("name"),
        cap,
    );
    Ok(Value::Null)
}

pub fn op_names_get_doc_title(cache: &mut DisplayNameCache, payload: &Value) -> RpcResult<Value> {
    let Some(owner) = payload.get("owner").and_then(Value::as_i64) else {
        return Ok(Value::String(String::new()));
    };
    let cid = norm_doc_id(payload.get("content_id"));
    if cid.is_empty() {
        return Ok(Value::String(String::new()));
    }
    Ok(Value::String(cache.read(owner, "doc_title", &cid)))
}

pub fn op_names_set_doc_title(cache: &mut DisplayNameCache, payload: &Value) -> RpcResult<Value> {
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let cap = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(2000) as usize;
    set_doc_title_inner(
        cache,
        owner,
        payload.get("content_id"),
        payload.get("title"),
        cap,
    );
    Ok(Value::Null)
}

pub fn op_names_get_project_url(cache: &mut DisplayNameCache, payload: &Value) -> RpcResult<Value> {
    let pid = norm_project_id(payload.get("project_id"));
    if pid.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let (cached, base) = if let Some(owner) = payload.get("owner").and_then(Value::as_i64) {
        (
            cache.read(owner, "project_url", &pid),
            cache.read(owner, "overleaf_base", ""),
        )
    } else {
        (String::new(), String::new())
    };
    if !cached.is_empty() {
        return Ok(Value::String(cached));
    }
    let effective = if base.is_empty() {
        DEFAULT_OVERLEAF_BASE
    } else {
        base.as_str()
    };
    Ok(Value::String(format!(
        "{}/project/{pid}",
        effective.trim_end_matches('/')
    )))
}

pub fn op_names_get_doc_url(cache: &mut DisplayNameCache, payload: &Value) -> RpcResult<Value> {
    let cid = norm_doc_id(payload.get("content_id"));
    if cid.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let default_base = payload
        .get("default_base")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (cached, base) = if let Some(owner) = payload.get("owner").and_then(Value::as_i64) {
        (
            cache.read(owner, "doc_url", &cid),
            cache.read(owner, "xuecheng_base", ""),
        )
    } else {
        (String::new(), String::new())
    };
    if !cached.is_empty() {
        return Ok(Value::String(cached));
    }
    let effective = if !base.is_empty() {
        base.as_str()
    } else {
        default_base
    };
    if effective.is_empty() {
        return Ok(Value::String(String::new()));
    }
    Ok(Value::String(format!(
        "{}/collabpage/{cid}",
        effective.trim_end_matches('/')
    )))
}

pub fn op_names_clear(cache: &mut DisplayNameCache, payload: &Value) -> RpcResult<Value> {
    let owner = payload.get("owner").and_then(Value::as_i64);
    cache.clear(owner);
    Ok(Value::Null)
}

pub fn op_names_ingest(cache: &mut DisplayNameCache, payload: &Value) -> RpcResult<Value> {
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let cap = payload
        .get("capacity")
        .and_then(Value::as_u64)
        .unwrap_or(2000) as usize;
    let fn_name = match payload.get("fn_name") {
        Some(Value::String(s)) if s.chars().count() <= 256 => s.as_str(),
        _ => return Ok(json!(0)),
    };
    let is_overleaf = fn_name.contains("__overleaf__");
    let is_xuecheng = fn_name.contains("__xuecheng__");
    if !(is_overleaf || is_xuecheng) {
        return Ok(json!(0));
    }
    let tool_content = payload.get("tool_content").unwrap_or(&Value::Null);
    let text_truncated: Option<String> = tool_content
        .as_str()
        .map(|s| s.chars().take(MAX_INGEST_CHARS).collect());
    let parsed: Option<Value> = match &text_truncated {
        Some(t) => try_json(t),
        None if !tool_content.is_null() => Some(tool_content.clone()),
        None => None,
    };

    let mut learned = 0usize;
    if let Some(ref p) = parsed {
        learned += ingest_obj(cache, p, owner, is_overleaf, is_xuecheng, cap);
    }
    if let Some(ref tc) = text_truncated {
        if is_overleaf && tc.contains("project_id:") {
            if let (Some(mp), Some(mn)) =
                (create_pid_re().captures(tc), create_name_re().captures(tc))
            {
                let pid = Value::String(mp[1].to_owned());
                let name = Value::String(mn[1].to_owned());
                set_project_name_inner(cache, owner, Some(&pid), Some(&name), cap);
                learned += 1;
            }
        }
        if is_overleaf {
            if let Some(m) = status_summary_re().captures(tc) {
                let title = m[1].trim();
                if !title.is_empty() {
                    let pid = Value::String(m[2].to_owned());
                    let name = Value::String(title.to_owned());
                    set_project_name_inner(cache, owner, Some(&pid), Some(&name), cap);
                    learned += 1;
                }
            }
        }
    }
    if is_xuecheng {
        if let (Some(fn_args), Some(Value::Object(pobj))) =
            (payload.get("fn_args").and_then(Value::as_object), &parsed)
        {
            let cid = extract_doc_id(fn_args.get("doc"));
            if !cid.is_empty() {
                let mut title = String::new();
                if let Some(Value::String(t)) = pobj.get("title") {
                    if !t
                        .chars()
                        .take(MAX_LABEL_CHARS)
                        .collect::<String>()
                        .trim()
                        .is_empty()
                    {
                        title = t.clone();
                    }
                }
                if title.is_empty() {
                    if let Some(meta) = pobj.get("meta").and_then(Value::as_object) {
                        let cand = meta
                            .get("contentTitle")
                            .filter(|v| py_truthy(Some(v)))
                            .or_else(|| meta.get("title"));
                        if let Some(Value::String(t2)) = cand {
                            if !t2
                                .chars()
                                .take(MAX_LABEL_CHARS)
                                .collect::<String>()
                                .trim()
                                .is_empty()
                            {
                                title = t2.clone();
                            }
                        }
                    }
                }
                if !title.is_empty() {
                    let cid_v = Value::String(cid.clone());
                    let title_v = Value::String(title.clone());
                    if set_doc_title_inner(cache, owner, Some(&cid_v), Some(&title_v), cap)
                        && cache.read(owner, "doc_title", &cid) == title.trim()
                    {
                        learned += 1;
                    }
                }
            }
        }
    }
    if let Some(ref tc) = text_truncated {
        if !tc.is_empty() {
            let (re, base_kind, res_kind) = if is_overleaf {
                (overleaf_url_re(), "overleaf_base", "project_url")
            } else {
                (km_full_url_re(), "xuecheng_base", "doc_url")
            };
            for (index, caps) in re.captures_iter(tc).enumerate() {
                if index >= MAX_INGEST_NODES {
                    break;
                }
                let base = safe_base(&caps[1]);
                if base.is_empty() {
                    continue;
                }
                if cache.read(owner, base_kind, "").is_empty() {
                    cache.write(owner, base_kind, "", base, cap);
                }
                cache.write(owner, res_kind, &caps[2], caps[0].to_owned(), cap);
            }
        }
    }
    Ok(json!(learned))
}

pub fn op_names_safe_base(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(safe_base(val)))
}

pub fn op_names_extract_doc_id(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(extract_doc_id(payload.get("value"))))
}

// ── Client Error Classification & Formatting (lib/mcp/client/_errors.py) ────

pub fn op_classify_error(payload: &Value) -> RpcResult<Value> {
    let code = payload.get("code").and_then(Value::as_i64);
    let type_name = payload
        .get("type_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let is_timeout_inst = payload
        .get("is_timeout_instance")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_sdk_proto = payload
        .get("is_sdk_protocol_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let low = text.to_lowercase();

    let is_transport_dead = if let Some(c) = code {
        c == MCP_CONNECTION_CLOSED
    } else if matches!(
        type_name,
        "ClosedResourceError"
            | "BrokenResourceError"
            | "EndOfStream"
            | "BrokenPipeError"
            | "ConnectionResetError"
            | "ConnectionError"
    ) {
        true
    } else {
        [
            "connection closed",
            "broken pipe",
            "closed resource",
            "connection reset",
            "end of stream",
            "transport closed",
            "session is closed",
            "peer closed",
        ]
        .iter()
        .any(|n| low.contains(n))
    };

    let is_call_timeout = if let Some(c) = code {
        c == MCP_REQUEST_TIMEOUT
    } else if is_timeout_inst {
        true
    } else if is_sdk_proto || matches!(type_name, "TimeoutError" | "McpError" | "MCPError") {
        low.contains("timed out while waiting") || low.contains("timeout")
    } else {
        false
    };

    let is_peer_answered = if is_call_timeout || is_transport_dead {
        false
    } else if code.is_some() || is_sdk_proto {
        true
    } else {
        matches!(type_name, "McpError" | "MCPError")
    };

    let is_method_not_found = if let Some(c) = code {
        c == JSONRPC_METHOD_NOT_FOUND
    } else {
        is_peer_answered && low.contains("method not found")
    };

    Ok(json!({
        "is_transport_dead": is_transport_dead,
        "is_call_timeout": is_call_timeout,
        "is_peer_answered": is_peer_answered,
        "is_method_not_found": is_method_not_found,
    }))
}

pub fn op_format_connect_error(payload: &Value) -> RpcResult<Value> {
    let server_name = payload
        .get("server_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cause_raw = payload.get("cause").and_then(Value::as_str).unwrap_or("");
    let stderr_tail = payload
        .get("stderr_tail")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut cause = cause_raw.trim().to_owned();
    if cause == "Connection closed" {
        cause = "Connection closed by server during initialize (the launcher started but exited before completing the MCP handshake)".to_owned();
    }
    let mut msg = format!("MCP server {}: {cause}", py_repr_str(server_name));
    if !stderr_tail.is_empty() {
        let chars = stderr_tail.chars().count();
        let tail = if chars > 1500 {
            format!(
                "…{}",
                stderr_tail.chars().skip(chars - 1500).collect::<String>()
            )
        } else {
            stderr_tail.to_owned()
        };
        msg.push_str(&format!("\n\nServer stderr (tail):\n{tail}"));
    }
    Ok(Value::String(scrub_text(&msg)))
}

pub fn op_stderr_tail_text(payload: &Value) -> RpcResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let truncated = payload
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sliced = if truncated {
        match text.split_once('\n') {
            Some((_, rest)) => rest,
            None => text,
        }
    } else {
        text
    };
    Ok(Value::String(sliced.trim().to_owned()))
}

// ── Launcher Hints & Vendoring Helpers (lib/mcp/client/_install.py, _vendor.py) ──

pub fn op_launcher_install_hint(payload: &Value) -> RpcResult<Value> {
    let command = payload.get("command").and_then(Value::as_str).unwrap_or("");
    let base = command.rsplit('/').next().unwrap_or(command);
    if let Some(src) = payload
        .get("vendored_src")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let why = payload.get("why").and_then(Value::as_str).unwrap_or("");
        let warm_cmd = format!(
            "uv run --no-project --with-editable {src} python -c 'import {}'",
            base.replace('-', "_")
        );
        let mut msg = format!(
            "{} is a bundled MCP server launched isolated from {} via `uv run --with-editable`, but the env could not be resolved. ",
            py_repr_str(base),
            py_repr_str(src)
        );
        if !why.is_empty() {
            msg.push_str(&format!("Reason: {why}. "));
        }
        msg.push_str(&format!(
            "Verify the source is intact and the warm succeeds manually:\n    {warm_cmd}\nAlso check that `uv` itself is on PATH, then click Reinstall."
        ));
        return Ok(Value::String(msg));
    }
    if let Some(vp) = payload
        .get("vendor_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(Value::String(format!(
            "This project bundles {} under {}. It launches isolated via `uv run --no-project --with-editable {vp} {base}`; check that `uv` is on PATH and that the source tree is intact, then restart Tofu.",
            py_repr_str(base),
            py_repr_str(vp)
        )));
    }
    let hint = match base {
        "uvx" => "Install uv (provides uvx): `curl -LsSf https://astral.sh/uv/install.sh | sh` (or install uv in a project .venv). Tofu discovers ~/.local/bin on the next call.".to_owned(),
        "npx" => "Install Node.js (provides npx): https://nodejs.org/ (LTS recommended). After install, restart Tofu.".to_owned(),
        "pipx" => "Install pipx: `python3 -m pip install --user pipx && pipx ensurepath`. After install, restart Tofu.".to_owned(),
        "node" => "Install Node.js: https://nodejs.org/ (LTS recommended).".to_owned(),
        "python3" => "Python 3 is missing from PATH — very unusual. Check your shell PATH.".to_owned(),
        _ => format!(
            "Install {} via your package manager, or make sure it is on PATH.",
            py_repr_str(command)
        ),
    };
    Ok(Value::String(hint))
}

fn py_urlsplit_egress(raw: &str) -> String {
    let cleaned: String = raw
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
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            scheme = head.to_ascii_lowercase();
            rest = &rest[i + 1..];
        }
    }
    let Some(after) = rest.strip_prefix("//") else {
        return format!("{scheme}://::");
    };
    let netloc = after.split(['/', '?', '#']).next().unwrap_or_default();
    let (userinfo, hostinfo) = match netloc.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, netloc),
    };
    let username = userinfo
        .map(|u| u.split_once(':').map(|(user, _)| user).unwrap_or(u))
        .unwrap_or("");
    let (host_raw, port_raw) = if let Some(inner) = hostinfo.strip_prefix('[') {
        let Some((bracketed, tail)) = inner.split_once(']') else {
            return "unparsed".to_owned();
        };
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return "unparsed".to_owned();
        };
        (bracketed, port)
    } else {
        if hostinfo.contains('[') || hostinfo.contains(']') {
            return "unparsed".to_owned();
        }
        match hostinfo.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostinfo, None),
        }
    };
    let port_str = match port_raw {
        None | Some("") => String::new(),
        Some(p) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return "unparsed".to_owned();
            }
            match p.parse::<u32>() {
                Ok(0) => String::new(),
                Ok(n) if n <= 65535 => n.to_string(),
                _ => return "unparsed".to_owned(),
            }
        }
    };
    let hostname = if host_raw.is_empty() {
        String::new()
    } else {
        match host_raw.split_once('%') {
            Some((h, z)) => format!("{}%{z}", h.to_lowercase()),
            None => host_raw.to_lowercase(),
        }
    };
    format!("{scheme}://{hostname}:{port_str}:{username}")
}

pub fn op_vendor_egress_identity(payload: &Value) -> RpcResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    if url.is_empty() {
        return Ok(Value::String("direct".to_owned()));
    }
    Ok(Value::String(py_urlsplit_egress(url)))
}

pub fn op_vendor_is_index_unreachable(payload: &Value) -> RpcResult<Value> {
    let low = payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let dns = low.contains("dns error")
        || low.contains("name or service not known")
        || low.contains("temporary failure in name resolution")
        || low.contains("could not resolve host");
    Ok(Value::Bool(
        dns && (low.contains("pypi") || low.contains("simple")),
    ))
}

pub fn op_vendor_excluded_dir(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(
        VENDOR_EXCLUDE_DIRS.contains(&name) || name.ends_with(".egg-info"),
    ))
}

pub fn op_vendor_excluded_file(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Bool(
        name.ends_with(".pyc")
            || name.ends_with(".egg-link")
            || matches!(name, "JOURNAL.md" | "citadel (1).zip"),
    ))
}

pub fn op_vendor_snapshot_diff(payload: &Value) -> RpcResult<Value> {
    let to_map = |key: &str| -> HashMap<String, (i64, i64)> {
        payload
            .get(key)
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        let arr = v.as_array()?;
                        Some((k.clone(), (arr.first()?.as_i64()?, arr.get(1)?.as_i64()?)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let sib = to_map("sibling");
    let snap = to_map("snapshot");
    if sib == snap {
        return Ok(Value::String(String::new()));
    }
    let sib_keys: HashSet<&String> = sib.keys().collect();
    let snap_keys: HashSet<&String> = snap.keys().collect();
    let mut missing: Vec<&str> = sib_keys
        .difference(&snap_keys)
        .map(|s| s.as_str())
        .collect();
    missing.sort();
    let mut extra: Vec<&str> = snap_keys
        .difference(&sib_keys)
        .map(|s| s.as_str())
        .collect();
    extra.sort();
    let mut changed: Vec<&str> = sib_keys
        .intersection(&snap_keys)
        .filter(|&&k| sib[k] != snap[k])
        .map(|s| s.as_str())
        .collect();
    changed.sort();

    let mut parts: Vec<String> = Vec::new();
    if !missing.is_empty() {
        let preview = missing
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("{} new/missing (e.g. {preview})", missing.len()));
    }
    if !changed.is_empty() {
        let preview = changed
            .iter()
            .take(3)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("{} changed (e.g. {preview})", changed.len()));
    }
    if !extra.is_empty() {
        let preview = extra.iter().take(3).copied().collect::<Vec<_>>().join(", ");
        parts.push(format!("{} stale-extra (e.g. {preview})", extra.len()));
    }
    let reason = if parts.is_empty() {
        "content differs".to_owned()
    } else {
        parts.join("; ")
    };
    Ok(Value::String(reason))
}

pub fn op_vendor_exact_pin_exemptions(payload: &Value) -> RpcResult<Value> {
    let deps = payload
        .get("dependencies")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut names: BTreeSet<String> = BTreeSet::new();
    for req in deps {
        let raw = req.as_str().unwrap_or("");
        let head = raw.split(';').next().unwrap_or("");
        if let Some(caps) = exact_pin_re().captures(head) {
            let norm = norm_pkg_re().replace_all(&caps[1], "-").to_lowercase();
            names.insert(norm);
        }
    }
    Ok(json!(names.into_iter().collect::<Vec<_>>()))
}
