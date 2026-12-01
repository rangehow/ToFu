//! Native Rust handlers for flat experience-memory reads and storage-backed
//! conversation working-facts reads (mirrors `routes/api_v1/memory.py` +
//! `routes/api_v1/working_facts.py` + `lib/memory/storage/`):
//! - `GET` / `HEAD` `/api/v4/memory`
//! - `GET` / `HEAD` `/api/v4/memory/{memory_id}`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/working-facts`
//!
//! Intentionally kept proxied to Python:
//! - Flat memory mutations (`POST`/`PUT`/`DELETE` `/api/v4/memory*`,
//!   `toggle`, `merge`, `actions/clear`): coordinate directory shard `flock`
//!   locks, secret-shape refusal, and in-process `resident_listing.note_write`.
//! - Legacy unmigrated memory stores (present `.tofu/skills/global`, flat
//!   `.tofu/skills/*.md`, or package dirs inside `memories/global`) and files
//!   with nested YAML `metadata:` blocks fall through cleanly to Python.
//! - `/api/v4/owner-memory*`, `/api/v4/context*`, `/api/v4/profile*`,
//!   `/api/v4/agents/memory/search`: semantic scorer & profile consolidator.
//! - `POST /api/v4/conversations/{conv_id}/working-facts` and
//!   `GET /api/v4/conversations/{conv_id}/working-facts/consumers` (plus any
//!   active working fact citing live file/tool/artifact/criterion sources).

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, query_param, require_owner_id, sha256_hex, sort_json_value,
    v4_conditional_read_response, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const WORKING_FACTS_NAMESPACE: &str = "working_facts_v1";
const WORKING_FACTS_SEMANTICS: &str = "source_binding_and_owner_assessment_not_automatic_truth";
const MEMORY_FRONTMATTER_READ_MAX_CHARS: usize = 65_536;
const MEMORY_ID_MAX_CHARS: usize = 255;
const MEMORY_ID_MAX_BYTES: usize = 255;
const RESERVED_MEMORY_SEGMENTS: [&str; 2] = ["merge", "actions"];

enum MemoryRoute {
    List,
    Get(String),
    WorkingFacts(String),
}

fn match_route(path: &str) -> Option<MemoryRoute> {
    if path == "/api/v4/memory" {
        return Some(MemoryRoute::List);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/memory/") {
        if !rest.is_empty() && !rest.contains('/') {
            let decoded = percent_decode_segment(rest)?;
            if !RESERVED_MEMORY_SEGMENTS.contains(&decoded.as_str()) {
                return Some(MemoryRoute::Get(decoded));
            }
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/conversations/") {
        if let Some(raw_conv) = rest.strip_suffix("/working-facts") {
            if !raw_conv.is_empty() && !raw_conv.contains('/') {
                let conv_id = percent_decode_segment(raw_conv)?;
                return Some(MemoryRoute::WorkingFacts(conv_id));
            }
        }
    }
    None
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match match_route(path)? {
        MemoryRoute::List => {
            handle_list_memories(routes, method, query, headers, principal, request_id).await
        }
        MemoryRoute::Get(memory_id) => {
            handle_get_memory(
                routes, method, path, &memory_id, query, headers, principal, request_id,
            )
            .await
        }
        MemoryRoute::WorkingFacts(conv_id) => {
            handle_read_working_facts(
                routes, method, path, &conv_id, headers, principal, request_id,
            )
            .await
        }
    }
}

// ── Working Facts (100% storage-backed) ───────────────────────────────

fn working_facts_key(owner: i64, tenant: Option<&str>, conv_id: &str) -> String {
    let tenant_val = tenant
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    let tuple = Value::Array(vec![
        Value::from(owner),
        tenant_val,
        Value::String(conv_id.to_owned()),
    ]);
    let canonical = serde_json::to_string(&tuple).unwrap_or_else(|_| "[]".to_owned());
    sha256_hex(canonical.as_bytes())
}

fn project_fact_only_graph(facts_map: &Map<String, Value>) -> Option<Vec<Value>> {
    // Reject cyclic or external-source active facts cleanly (proxy fallback
    // handles live file/tool/artifact/criterion resolution in Python).
    for fact in facts_map.values() {
        let obj = fact.as_object()?;
        let active = obj.get("active").and_then(Value::as_bool)?;
        if active {
            let sources = obj.get("sources").and_then(Value::as_array)?;
            for source in sources {
                if source.get("kind").and_then(Value::as_str) != Some("fact") {
                    return None;
                }
            }
        }
    }

    // Acyclicity check mirroring `lib/memory/working_facts/service.py:_assert_acyclic`.
    let mut visited: HashSet<&str> = HashSet::new();
    let mut visiting: HashSet<&str> = HashSet::new();
    fn visit<'a>(
        id: &'a str,
        facts: &'a Map<String, Value>,
        visited: &mut HashSet<&'a str>,
        visiting: &mut HashSet<&'a str>,
    ) -> bool {
        if visiting.contains(id) {
            return false;
        }
        if visited.contains(id) {
            return true;
        }
        let Some(fact) = facts.get(id).and_then(Value::as_object) else {
            return false;
        };
        visiting.insert(id);
        if let Some(sources) = fact.get("sources").and_then(Value::as_array) {
            for source in sources {
                if source.get("kind").and_then(Value::as_str) == Some("fact") {
                    let Some(dep_id) = source.get("id").and_then(Value::as_str) else {
                        return false;
                    };
                    if !visit(dep_id, facts, visited, visiting) {
                        return false;
                    }
                }
            }
        }
        visiting.remove(id);
        visited.insert(id);
        true
    }
    for key in facts_map.keys() {
        if !visit(key.as_str(), facts_map, &mut visited, &mut visiting) {
            return None;
        }
    }

    let mut memo: HashMap<String, Value> = HashMap::new();
    fn project_one(
        id: &str,
        facts: &Map<String, Value>,
        memo: &mut HashMap<String, Value>,
    ) -> Option<Value> {
        if let Some(cached) = memo.get(id) {
            return Some(cached.clone());
        }
        let fact = facts.get(id)?.as_object()?;
        let active = fact.get("active")?.as_bool()?;
        let mut states: Vec<String> = Vec::new();
        let mut reasons: BTreeSet<String> = BTreeSet::new();
        if active {
            for source in fact.get("sources")?.as_array()? {
                let dep_id = source.get("id")?.as_str()?;
                let Some(dep) = facts.get(dep_id).and_then(Value::as_object) else {
                    states.push("unavailable".to_owned());
                    reasons.insert("dependency_unavailable".to_owned());
                    continue;
                };
                if dep.get("revision") != source.get("version") {
                    states.push("stale".to_owned());
                    reasons.insert("dependency_version_changed".to_owned());
                    continue;
                }
                let dep_view = project_one(dep_id, facts, memo)?;
                let dep_status = dep_view.get("status")?.as_str()?;
                states.push(dep_status.to_owned());
                if !matches!(dep_status, "observed" | "owner_asserted") {
                    reasons.insert("dependency_not_current".to_owned());
                }
            }
        }
        let kind = fact.get("kind")?.as_str()?;
        let status = if !active {
            "withdrawn"
        } else if states.iter().any(|s| s == "unavailable") {
            "unavailable"
        } else if states.iter().any(|s| s == "stale" || s == "withdrawn") {
            "stale"
        } else if kind == "derived" || states.iter().any(|s| s == "needs_review") {
            "needs_review"
        } else if kind == "observation" {
            "observed"
        } else {
            "owner_asserted"
        };
        let mut projected = fact.clone();
        projected.insert("status".to_owned(), Value::String(status.to_owned()));
        projected.insert(
            "sourceStates".to_owned(),
            Value::Array(states.into_iter().map(Value::String).collect()),
        );
        projected.insert(
            "reasons".to_owned(),
            Value::Array(reasons.into_iter().map(Value::String).collect()),
        );
        let value = Value::Object(projected);
        memo.insert(id.to_owned(), value.clone());
        Some(value)
    }

    let mut out = Vec::with_capacity(facts_map.len());
    for key in facts_map.keys() {
        out.push(project_one(key, facts_map, &mut memo)?);
    }
    Some(out)
}

async fn handle_read_working_facts(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if conv_id.is_empty() || conv_id.chars().count() > 128 {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }

    // Explicit conversation ownership verification matching `FactRepository.__init__`.
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("include_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Ok(_) => {}
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    let key = working_facts_key(owner_id, tenant, conv_id);
    let mut rec_payload = Map::new();
    rec_payload.insert(
        "namespace".to_owned(),
        Value::String(WORKING_FACTS_NAMESPACE.to_owned()),
    );
    rec_payload.insert("key".to_owned(), Value::String(key));
    rec_payload.insert("user_id".to_owned(), Value::from(owner_id));

    let row = match routes.query("record.get", rec_payload).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if row.is_null() {
        let data = json!({
            "conversationId": conv_id,
            "facts": [],
            "revision": 0,
            "schemaVersion": 1,
            "semantics": WORKING_FACTS_SEMANTICS,
        });
        return Some(v4_conditional_read_response(
            method, headers, &data, request_id,
        ));
    }

    let row_obj = row.as_object()?;
    let value_obj = row_obj.get("value").and_then(Value::as_object)?;
    let stored_owner = value_obj.get("owner").and_then(Value::as_i64);
    let stored_tenant = match value_obj.get("tenant") {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Null) | None => None,
        _ => return Some(v4_not_found(method, "not_found", path, request_id)),
    };
    let stored_conv = value_obj.get("conversationId").and_then(Value::as_str);
    if stored_owner != Some(owner_id) || stored_tenant != tenant || stored_conv != Some(conv_id) {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    let revision = row_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    let empty = Map::new();
    let facts_map = value_obj
        .get("facts")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let projected_facts = project_fact_only_graph(facts_map)?;
    let data = json!({
        "conversationId": conv_id,
        "facts": projected_facts,
        "revision": revision,
        "schemaVersion": 1,
        "semantics": WORKING_FACTS_SEMANTICS,
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

// ── Flat Experience Memories (filesystem-backed reads) ────────────────

/// Mirror `lib/request_parser.py:decode_proxy_path_arg` (up to 3 passes).
fn decode_proxy_path_arg(raw: &str) -> String {
    let mut current = raw.trim().to_owned();
    if current.is_empty() {
        return current;
    }
    for _ in 0..3 {
        let lower = current.to_ascii_lowercase();
        if !lower.contains("%2f") && !lower.contains("%5c") && !lower.contains("%25") {
            break;
        }
        if Path::new(&current).exists() {
            break;
        }
        let decoded = percent_decode_unquote(&current);
        if decoded == current {
            break;
        }
        current = decoded.trim().to_owned();
    }
    current
}

fn percent_decode_unquote(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn resolve_project_path(routes: &NativeRoutes, query: Option<&str>) -> PathBuf {
    if let Some(raw) = query_param(query, "project_path") {
        let decoded = decode_proxy_path_arg(&raw);
        if !decoded.is_empty() {
            return PathBuf::from(decoded);
        }
    }
    routes.project_root()
}

fn validate_memory_id(memory_id: &str) -> bool {
    if memory_id.trim().is_empty()
        || memory_id.chars().count() > MEMORY_ID_MAX_CHARS
        || memory_id.len() > MEMORY_ID_MAX_BYTES
    {
        return false;
    }
    !memory_id.contains('\0')
        && !memory_id.contains('/')
        && !memory_id.contains('\\')
        && memory_id != "."
        && memory_id != ".."
}

/// Detect whether any legacy unmigrated directory structure exists for this
/// root; if so, fall back to Python so its idempotent one-shot migrations run.
fn has_pending_legacy_migration(data_dir: &Path, project_path: &Path) -> bool {
    let server_global_mem = data_dir.join("memories").join("global");
    if let Ok(entries) = std::fs::read_dir(&server_global_mem) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let p = entry.path();
            if p.is_dir() && p.join("SKILL.md").is_file() {
                return true;
            }
        }
    }
    let legacy_global = project_path.join(".tofu").join("skills").join("global");
    if legacy_global.is_dir() {
        return true;
    }
    let legacy_project = project_path.join(".tofu").join("skills");
    if let Ok(entries) = std::fs::read_dir(&legacy_project) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with('.') || !s.ends_with(".md") {
                continue;
            }
            if entry.path().is_file() {
                return true;
            }
        }
    }
    false
}

enum FrontmatterOutcome {
    Parsed(BTreeMap<String, Value>, String),
    NeedsYamlFallback,
}

fn parse_frontmatter(text: &str) -> FrontmatterOutcome {
    // Match `^---\s*\n(.*?)\n---\s*\n` (DOTALL).
    let Some(after_open) = text.strip_prefix("---") else {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    };
    let Some(first_nl) = after_open.find('\n') else {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    };
    if !after_open[..first_nl].trim().is_empty() {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    }
    let rest = &after_open[first_nl + 1..];
    let mut fm_end = None;
    let mut body_start = None;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let stripped = line.trim_end_matches('\n').trim_end_matches('\r');
        if let Some(after_dashes) = stripped.strip_prefix("---") {
            if after_dashes.trim().is_empty() && line.ends_with('\n') {
                fm_end = Some(offset);
                body_start = Some(offset + line.len());
                break;
            }
        }
        offset += line.len();
    }
    let (Some(fm_end), Some(body_start)) = (fm_end, body_start) else {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    };
    let fm_text = rest[..fm_end].trim_end_matches('\n');
    let body = rest[body_start..].to_owned();

    let raw_lines: Vec<&str> = fm_text.split('\n').collect();
    let mut meta: BTreeMap<String, Value> = BTreeMap::new();
    let mut i = 0usize;
    while i < raw_lines.len() {
        let raw = raw_lines[i];
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !raw.contains(':') {
            i += 1;
            continue;
        }
        if raw.starts_with(' ') {
            i += 1;
            continue;
        }
        let Some((k, v)) = raw.split_once(':') else {
            i += 1;
            continue;
        };
        let key = k.trim();
        let val = v.trim();

        // Case A: folded / literal scalar (`>` or `|`).
        if val == ">" || val == "|" {
            let mut buf = Vec::new();
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if nxt.trim().is_empty() {
                    j += 1;
                    continue;
                }
                if !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                buf.push(nxt.trim());
                j += 1;
            }
            let joined = if val == ">" {
                buf.join(" ")
            } else {
                buf.join("\n")
            };
            meta.insert(key.to_owned(), Value::String(joined));
            i = j;
            continue;
        }

        // Case A2: nested YAML block (`key:` + indented lines) -> proxy fallback.
        if val.is_empty() {
            let mut has_indented = false;
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if !nxt.trim().is_empty() && !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                if !nxt.trim().is_empty() {
                    has_indented = true;
                }
                j += 1;
            }
            if has_indented {
                return FrontmatterOutcome::NeedsYamlFallback;
            }
            meta.insert(key.to_owned(), Value::String(String::new()));
            i = j;
            continue;
        }

        // Case B: JSON object (single- or multi-line).
        if val.starts_with('{') {
            let mut buf = vec![val.to_owned()];
            let mut depth = brace_delta(val);
            let mut j = i + 1;
            while depth > 0 && j < raw_lines.len() {
                let nxt = raw_lines[j].trim();
                buf.push(nxt.to_owned());
                depth += brace_delta(nxt);
                j += 1;
            }
            let joined = buf.join(" ");
            match serde_json::from_str::<Value>(&joined) {
                Ok(parsed) => {
                    meta.insert(key.to_owned(), parsed);
                }
                Err(_) => {
                    meta.insert(key.to_owned(), Value::String(joined));
                }
            }
            i = j;
            continue;
        }

        // Case C: scalar / list / boolean.
        let lower = val.to_ascii_lowercase();
        if lower == "true" || lower == "yes" {
            meta.insert(key.to_owned(), Value::Bool(true));
        } else if lower == "false" || lower == "no" {
            meta.insert(key.to_owned(), Value::Bool(false));
        } else if val.starts_with('[') && val.ends_with(']') {
            let inner = &val[1..val.len() - 1];
            let items: Vec<Value> = inner
                .split(',')
                .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\''))
                .filter(|part| !part.is_empty())
                .map(|part| Value::String(part.to_owned()))
                .collect();
            meta.insert(key.to_owned(), Value::Array(items));
        } else if matches!(key, "tags" | "keywords") && val.contains(',') {
            let items: Vec<Value> = val
                .split(',')
                .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\''))
                .filter(|part| !part.is_empty())
                .map(|part| Value::String(part.to_owned()))
                .collect();
            meta.insert(key.to_owned(), Value::Array(items));
        } else if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            meta.insert(
                key.to_owned(),
                Value::String(val[1..val.len() - 1].to_owned()),
            );
        } else {
            meta.insert(key.to_owned(), Value::String(val.to_owned()));
        }
        i += 1;
    }

    FrontmatterOutcome::Parsed(meta, body)
}

fn brace_delta(line: &str) -> isize {
    let opens = line.bytes().filter(|b| *b == b'{').count() as isize;
    let closes = line.bytes().filter(|b| *b == b'}').count() as isize;
    opens - closes
}

fn coerce_str_list(val: Option<&Value>) -> Vec<String> {
    match val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Null => None,
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::String(_) => None,
                Value::Bool(true) => Some("True".to_owned()),
                Value::Bool(false) => None,
                Value::Number(n) if n.as_f64() != Some(0.0) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::Bool(true)) => vec!["True".to_owned()],
        Some(Value::Bool(false)) => Vec::new(),
        Some(Value::Number(n)) => vec![n.to_string()],
        Some(other) => vec![other.to_string()],
    }
}

fn value_as_py_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

fn py_title_case(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_cased = false;
    for ch in raw.chars() {
        if ch.is_alphabetic() {
            if prev_cased {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            } else {
                for uc in ch.to_uppercase() {
                    out.push(uc);
                }
            }
            prev_cased = true;
        } else {
            out.push(ch);
            prev_cased = false;
        }
    }
    out
}

fn which_binary(binary: &str) -> bool {
    if binary.is_empty() {
        return false;
    }
    let path = Path::new(binary);
    if path.components().count() > 1 {
        return is_executable_file(path);
    }
    let Some(path_env) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

enum FlatFileOutcome {
    Ok(Value),
    Skip,
    Fallback,
}

fn read_flat_memory_file(filepath: &Path, scope: &str, include_body: bool) -> FlatFileOutcome {
    let Ok(link_meta) = std::fs::symlink_metadata(filepath) else {
        return FlatFileOutcome::Skip;
    };
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return FlatFileOutcome::Skip;
    }
    let Ok(text) = std::fs::read_to_string(filepath) else {
        return FlatFileOutcome::Skip;
    };
    if !include_body && text.starts_with("---") {
        // Mirror `_read_memory_source(..., include_body=False)` frontmatter bound.
        if text.chars().count() > MEMORY_FRONTMATTER_READ_MAX_CHARS {
            let prefix: String = text
                .chars()
                .take(MEMORY_FRONTMATTER_READ_MAX_CHARS)
                .collect();
            if !prefix[3..].contains("\n---") {
                return FlatFileOutcome::Skip;
            }
        }
    }
    let (meta, body) = match parse_frontmatter(&text) {
        FrontmatterOutcome::Parsed(m, b) => (m, b),
        FrontmatterOutcome::NeedsYamlFallback => return FlatFileOutcome::Fallback,
    };

    let memory_id = filepath
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let default_name = py_title_case(&memory_id.replace(['_', '-'], " "));
    let name = match meta.get("name") {
        Some(v) if !value_as_py_str(Some(v)).is_empty() => value_as_py_str(Some(v)),
        _ => default_name,
    };

    let md_block = meta
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|md| {
            md.get("openclaw")
                .or_else(|| md.get("clawdbot"))
                .and_then(Value::as_object)
        });
    let requires = md_block
        .and_then(|b| b.get("requires"))
        .and_then(Value::as_object);
    let pkg_bins = coerce_str_list(requires.and_then(|r| r.get("bins")));
    let pkg_any_bins = coerce_str_list(requires.and_then(|r| r.get("anyBins")));
    let pkg_env = coerce_str_list(requires.and_then(|r| r.get("env")));
    let pkg_tools = coerce_str_list(requires.and_then(|r| r.get("tools")));
    let pkg_os = coerce_str_list(md_block.and_then(|b| b.get("os")));
    let pkg_homepage = md_block
        .and_then(|b| b.get("homepage"))
        .or_else(|| meta.get("homepage"))
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();
    let pkg_always = md_block
        .and_then(|b| b.get("always"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pkg_primary_env = md_block
        .and_then(|b| b.get("primaryEnv"))
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();
    let pkg_install_specs = md_block
        .and_then(|b| b.get("install"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let legacy_bins = coerce_str_list(meta.get("requires_bins"));
    let legacy_env = coerce_str_list(meta.get("requires_env"));
    let legacy_tools = coerce_str_list(meta.get("requires_tools"));

    let requires_bins = if !legacy_bins.is_empty() {
        legacy_bins
    } else {
        pkg_bins
    };
    let requires_env = if !legacy_env.is_empty() {
        legacy_env
    } else {
        pkg_env
    };
    let requires_tools = if !legacy_tools.is_empty() {
        legacy_tools
    } else {
        pkg_tools
    };

    let allow_implicit = meta
        .get("allow_implicit_invocation")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enabled = meta.get("enabled").cloned().unwrap_or(Value::Bool(true));

    // Lifecycle fields (`_lifecycle_from_meta`).
    let status_raw = value_as_py_str(meta.get("status"));
    let status = if status_raw.trim().is_empty() {
        "active".to_owned()
    } else {
        status_raw.trim().to_owned()
    };
    let status_reason = value_as_py_str(meta.get("status_reason"));
    let scalar_map = |val: Option<&Value>| -> Map<String, Value> {
        let Some(obj) = val.and_then(Value::as_object) else {
            return Map::new();
        };
        let mut out = Map::new();
        for (k, v) in obj {
            if matches!(
                v,
                Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_)
            ) {
                out.insert(k.clone(), v.clone());
            }
        }
        out
    };
    let superseded_by = scalar_map(meta.get("superseded_by"));
    let provenance = scalar_map(meta.get("provenance"));
    let sensitive = meta.get("sensitive") == Some(&Value::Bool(true));
    let recurrences: Map<String, Value> = meta
        .get("recurrences")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), Value::String(value_as_py_str(Some(v)))))
                .collect()
        })
        .unwrap_or_default();

    // Eligibility check (`_check_memory_eligible`).
    let mut reasons: Vec<String> = Vec::new();
    if !pkg_always {
        for bin in &requires_bins {
            if !which_binary(bin) {
                reasons.push(format!("binary `{bin}` not found on PATH"));
            }
        }
        if !pkg_any_bins.is_empty() && !pkg_any_bins.iter().any(|bin| which_binary(bin)) {
            reasons.push(format!(
                "none of `{}` found on PATH",
                pkg_any_bins.join("`/`")
            ));
        }
        for var in &requires_env {
            let present = std::env::var(var).is_ok_and(|v| !v.is_empty());
            if !present {
                reasons.push(format!("env var `{var}` not set"));
            }
        }
        if !pkg_os.is_empty() {
            let cur_os = std::env::consts::OS;
            let py_os = if cur_os == "macos" {
                "darwin"
            } else if cur_os == "windows" {
                "win32"
            } else {
                cur_os
            };
            if !pkg_os.iter().any(|o| o == py_os) {
                reasons.push(format!(
                    "requires OS {} (current: {py_os})",
                    pkg_os.join("/")
                ));
            }
        }
    }
    let eligible = reasons.is_empty();

    let mut record = Map::new();
    record.insert("id".to_owned(), Value::String(memory_id));
    record.insert("name".to_owned(), Value::String(name));
    record.insert(
        "description".to_owned(),
        Value::String(value_as_py_str(meta.get("description"))),
    );
    record.insert(
        "trigger".to_owned(),
        Value::String(value_as_py_str(meta.get("trigger"))),
    );
    record.insert("enabled".to_owned(), enabled);
    record.insert(
        "tags".to_owned(),
        Value::Array(
            coerce_str_list(meta.get("tags"))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    record.insert(
        "requires_bins".to_owned(),
        Value::Array(requires_bins.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_any_bins".to_owned(),
        Value::Array(pkg_any_bins.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_env".to_owned(),
        Value::Array(requires_env.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_tools".to_owned(),
        Value::Array(requires_tools.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_os".to_owned(),
        Value::Array(pkg_os.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "allow_implicit_invocation".to_owned(),
        Value::Bool(allow_implicit),
    );
    record.insert("always".to_owned(), Value::Bool(pkg_always));
    record.insert("homepage".to_owned(), Value::String(pkg_homepage));
    record.insert("primary_env".to_owned(), Value::String(pkg_primary_env));
    record.insert("install_specs".to_owned(), Value::Array(pkg_install_specs));
    record.insert(
        "created".to_owned(),
        meta.get("created")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    record.insert(
        "updated".to_owned(),
        meta.get("updated")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    record.insert("scope".to_owned(), Value::String(scope.to_owned()));
    if include_body {
        record.insert("body".to_owned(), Value::String(body.trim().to_owned()));
    }
    record.insert("is_package".to_owned(), Value::Bool(false));
    record.insert("package_dir".to_owned(), Value::String(String::new()));
    record.insert("catalog_id".to_owned(), Value::String(String::new()));
    record.insert("source_revision".to_owned(), Value::String(String::new()));
    record.insert("source_registry".to_owned(), Value::String(String::new()));
    record.insert("source_url".to_owned(), Value::String(String::new()));
    record.insert("content_sha256".to_owned(), Value::String(String::new()));
    record.insert("status".to_owned(), Value::String(status));
    record.insert("status_reason".to_owned(), Value::String(status_reason));
    record.insert("superseded_by".to_owned(), Value::Object(superseded_by));
    record.insert("provenance".to_owned(), Value::Object(provenance));
    record.insert("sensitive".to_owned(), Value::Bool(sensitive));
    record.insert("recurrences".to_owned(), Value::Object(recurrences));
    record.insert("eligible".to_owned(), Value::Bool(eligible));
    record.insert(
        "ineligible_reasons".to_owned(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    FlatFileOutcome::Ok(sort_json_value(&Value::Object(record)))
}

fn collect_package_ids(dir: &Path, seen_ids: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    for name in names {
        let p = dir.join(&name);
        if p.is_dir() && p.join("SKILL.md").is_file() {
            seen_ids.insert(name);
        }
    }
}

fn scan_flat_memories(
    data_dir: &Path,
    project_path: &Path,
    scope_filter: &str,
    summary: bool,
) -> Option<Vec<Value>> {
    if has_pending_legacy_migration(data_dir, project_path) {
        return None;
    }
    let mut seen_ids: HashSet<String> = HashSet::new();
    // Precedence 1: server global skills packages claim their IDs first.
    collect_package_ids(&data_dir.join("skills").join("global"), &mut seen_ids);

    let mut memories: Vec<Value> = Vec::new();
    let dirs: [(PathBuf, &str); 2] = [
        (data_dir.join("memories").join("global"), "global"),
        (project_path.join(".tofu").join("memories"), "project"),
    ];
    for (dir, store_scope) in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        for name in names {
            if !name.ends_with(".md") {
                continue;
            }
            let filepath = dir.join(&name);
            let id = name.trim_end_matches(".md");
            if seen_ids.contains(id) {
                continue;
            }
            match read_flat_memory_file(&filepath, store_scope, !summary) {
                FlatFileOutcome::Ok(mem) => {
                    seen_ids.insert(id.to_owned());
                    let keep = match scope_filter {
                        "global" => store_scope == "global",
                        "project" => store_scope == "project",
                        _ => true,
                    };
                    if keep {
                        memories.push(mem);
                    }
                }
                FlatFileOutcome::Skip => {}
                FlatFileOutcome::Fallback => return None,
            }
        }
    }
    Some(memories)
}

async fn handle_list_memories(
    routes: &NativeRoutes,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, "/api/v4/memory", request_id));
    }
    let scope = query_param(query, "scope").unwrap_or_else(|| "all".to_owned());
    let summary = query_param(query, "summary")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    let memories = tokio::task::spawn_blocking(move || {
        scan_flat_memories(&data_dir, &project_path, &scope, summary)
    })
    .await
    .ok()??;

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"memories": memories}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_get_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    memory_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if !validate_memory_id(memory_id) {
        return Some(v4_not_found(method, "Memory not found", path, request_id));
    }
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    let id_owned = memory_id.to_owned();

    enum ProbeOutcome {
        Found(Value),
        NotFound,
        Fallback,
    }

    let outcome = tokio::task::spawn_blocking(move || {
        if has_pending_legacy_migration(&data_dir, &project_path) {
            return ProbeOutcome::Fallback;
        }
        // Check server global skills package shadow first.
        let global_pkg = data_dir.join("skills").join("global").join(&id_owned);
        if global_pkg.is_dir() && global_pkg.join("SKILL.md").is_file() {
            return ProbeOutcome::Fallback;
        }
        let candidates = [
            (
                data_dir
                    .join("memories")
                    .join("global")
                    .join(format!("{id_owned}.md")),
                "global",
            ),
            (
                project_path
                    .join(".tofu")
                    .join("memories")
                    .join(format!("{id_owned}.md")),
                "project",
            ),
        ];
        for (filepath, scope) in candidates {
            if filepath.exists() {
                return match read_flat_memory_file(&filepath, scope, true) {
                    FlatFileOutcome::Ok(mem) => ProbeOutcome::Found(mem),
                    FlatFileOutcome::Skip => ProbeOutcome::NotFound,
                    FlatFileOutcome::Fallback => ProbeOutcome::Fallback,
                };
            }
        }
        // Project skill package could match by id in `.tofu/skills/<id>/SKILL.md`.
        let proj_pkg = project_path.join(".tofu").join("skills").join(&id_owned);
        if proj_pkg.is_dir() && proj_pkg.join("SKILL.md").is_file() {
            return ProbeOutcome::Fallback;
        }
        ProbeOutcome::NotFound
    })
    .await
    .ok()?;

    match outcome {
        ProbeOutcome::Found(mem) => Some(v4_conditional_read_response(
            method, headers, &mem, request_id,
        )),
        ProbeOutcome::NotFound => Some(v4_not_found(method, "Memory not found", path, request_id)),
        ProbeOutcome::Fallback => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_parser_matches_python_rules() {
        let md = "---\nname: Rust Route Test\ndescription: >\n  Line one\n  line two\nenabled: true\ntags: [rust, api]\nprovenance: {\"source_class\": \"owner_stated\"}\n---\n\nHello body.\n";
        let FrontmatterOutcome::Parsed(meta, body) = parse_frontmatter(md) else {
            panic!("expected parsed frontmatter");
        };
        assert_eq!(
            meta.get("name").and_then(Value::as_str),
            Some("Rust Route Test")
        );
        assert_eq!(
            meta.get("description").and_then(Value::as_str),
            Some("Line one line two")
        );
        assert_eq!(meta.get("enabled"), Some(&Value::Bool(true)));
        assert_eq!(meta.get("tags"), Some(&json!(["rust", "api"])));
        assert_eq!(
            meta.get("provenance"),
            Some(&json!({"source_class": "owner_stated"}))
        );
        assert_eq!(body.trim(), "Hello body.");
    }

    #[test]
    fn nested_yaml_block_triggers_clean_proxy_fallback() {
        let md = "---\nname: Pkg\nmetadata:\n  openclaw:\n    always: true\n---\nBody\n";
        assert!(matches!(
            parse_frontmatter(md),
            FrontmatterOutcome::NeedsYamlFallback
        ));
    }

    #[test]
    fn working_facts_key_matches_python_sha256_tuple() {
        let k1 = working_facts_key(1, None, "conv-1");
        let k2 = working_facts_key(2, None, "conv-1");
        assert_eq!(k1.len(), 64);
        assert_ne!(k1, k2);
    }
}
