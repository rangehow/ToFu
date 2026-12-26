//! Native Rust handlers for agent utility endpoints
//! (delegating tokenization, BM25 ranking, secret redaction, and trust
//! classification to the authoritative `tofu-memory` crate):
//! - `POST` `/api/v4/agents/memory/search` (scope `agents:memory`)

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::auth_mode::AuthMode;
use crate::routes::{
    optional_str, parse_json_body, require_owner_id, tenant_id_str, v4_bad_request,
    v4_internal_error, v4_json_response, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tofu_memory::contracts::{
    lesson_trust_class, MEMORY_SEARCH_BODY_MAX_CHARS, MEMORY_SEARCH_TOP_K_DEFAULT,
    MEMORY_SEARCH_TOP_K_MAX, MEMORY_SEARCH_TOP_K_MIN,
};
use tofu_memory::redact::redact_all_secrets;

const OWNER_MEMORY_NAMESPACE: &str = "owner_memory_v1";

fn run_storage_migrations_once(data_dir: &std::path::Path, project_root: &std::path::Path) {
    static MIGRATED: OnceLock<Mutex<HashSet<(PathBuf, PathBuf)>>> = OnceLock::new();
    let key = (data_dir.to_path_buf(), project_root.to_path_buf());
    let set = MIGRATED.get_or_init(|| Mutex::new(HashSet::new()));
    if set.lock().unwrap_or_else(|p| p.into_inner()).contains(&key) {
        return;
    }
    crate::routes::memory::run_storage_migrations(data_dir, project_root);
    let mut guard = set.lock().unwrap_or_else(|p| p.into_inner());
    // Bounded evict-only retention matching route cache caps.
    if guard.len() >= crate::routes::project_workspace::GITIGNORE_REGISTRY_MAX_BASES {
        guard.clear();
    }
    guard.insert(key);
}

fn can_read_personal_flat_memories(routes: &NativeRoutes, owner_id: i64, tenant_id: &str) -> bool {
    // TODO(enterprise): flat `.md` memory directories on disk are single-owner
    // host state. Restrict them strictly to the personal owner in Open/Private
    // mode; secondary users and multi-tenant sessions use owner-scoped Storage V2
    // `owner_memory_v1` records exclusively.
    owner_id == PERSONAL_USER_ID
        && tenant_id.trim().is_empty()
        && matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        )
}

async fn load_owner_storage_memories(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant_id: &str,
) -> Result<Vec<Map<String, Value>>, crate::routes::RouteStorageError> {
    let prefix = format!("{owner_id}:");
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), json!(OWNER_MEMORY_NAMESPACE));
    payload.insert("user_id".to_owned(), json!(owner_id));
    payload.insert("prefix".to_owned(), json!(prefix));
    payload.insert("limit".to_owned(), json!(1000));
    let raw = routes.query("record.list", payload).await?;
    let rows = match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("records")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        let row_owner = val
            .get("owner_user_id")
            .or_else(|| val.get("owner"))
            .or_else(|| val.get("user_id"))
            .and_then(Value::as_i64);
        if let Some(uid) = row_owner {
            if uid != owner_id {
                continue;
            }
        }
        if !tenant_id.is_empty() {
            if let Some(row_tenant) = val
                .get("tenant_id")
                .or_else(|| val.get("tenantId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if row_tenant != tenant_id {
                    continue;
                }
            }
        }
        if val.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active")
            != "active"
        {
            continue;
        }
        out.push(val.clone());
    }
    Ok(out)
}

pub(crate) use tofu_memory::search::{bm25_rank, memory_tokenize};

pub(crate) fn redact_memory_secrets(text: &str) -> String {
    redact_all_secrets(text).into_owned()
}

pub(crate) fn memory_document_text(mem: &Map<String, Value>, include_body: bool) -> String {
    let mut parts: Vec<String> = vec![
        mem.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        mem.get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        mem.get("trigger")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    ];
    if let Some(tags) = mem.get("tags").and_then(Value::as_array) {
        for tag in tags {
            if let Some(s) = tag.as_str() {
                parts.push(s.to_owned());
            }
        }
    }
    if include_body {
        if let Some(body) = mem.get("body").and_then(Value::as_str) {
            if !body.is_empty() {
                let prefix: String = body.chars().take(MEMORY_SEARCH_BODY_MAX_CHARS).collect();
                parts.push(prefix);
            }
        }
    }
    parts.join(" ")
}

fn format_memory_matches(relevant: &[&Map<String, Value>], top_k: usize) -> String {
    let shown_count = relevant.len().min(top_k);
    let results = &relevant[..shown_count];
    let mut parts = vec![
        format!(
            "Found {} matching memories (showing top {shown_count}):",
            relevant.len()
        ),
        String::new(),
    ];
    for (idx, mem) in results.iter().enumerate() {
        let rank = idx + 1;
        let tags: Vec<&str> = mem
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!("  tags: {}", tags.join(", "))
        };
        let repeats = mem
            .get("recurrences")
            .and_then(Value::as_object)
            .map(Map::len)
            .unwrap_or(0);
        let repeat_str = if repeats > 0 {
            format!("; repeated {repeats}x")
        } else {
            String::new()
        };
        let name = mem.get("name").and_then(Value::as_str).unwrap_or("");
        let id = mem.get("id").and_then(Value::as_str).unwrap_or("");
        let scope = mem.get("scope").and_then(Value::as_str).unwrap_or("");
        let desc = mem.get("description").and_then(Value::as_str).unwrap_or("");
        let fp = mem.get("filepath").and_then(Value::as_str).unwrap_or("");
        let trust = lesson_trust_class(mem);
        parts.push(format!(
            "{rank}. **{name}** (id: {id}; scope: {scope}; trust: {trust}{repeat_str})\n   {desc}\n   path: {fp}{tag_str}"
        ));
    }
    let remaining = relevant.len() - shown_count;
    if remaining > 0 {
        parts.push(format!(
            "\n{remaining} more matches not shown. Refine your query for more specific results."
        ));
    }
    parts.push(
        "\nOpen one with search_memories(memory_id=\"<id>\"): its full text, trust and \
         provenance. Inferred means an agent report or unrecorded source: check it \
         before relying on it."
            .to_owned(),
    );
    redact_memory_secrets(&parts.join("\n"))
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/agents/memory/search"
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/agents/paper/report/poll" && matches!(method, &Method::GET | &Method::HEAD)
    {
        return crate::routes::paper::handle_paper_poll_idle(
            routes,
            true,
            "task not found (may have expired)",
            method,
            path,
            query,
            principal,
            request_id,
        )
        .await;
    }
    if path == "/api/v4/agents/paper/translate/poll"
        && matches!(method, &Method::GET | &Method::HEAD)
    {
        return crate::routes::paper::handle_paper_poll_idle(
            routes,
            true,
            "task not found (expired?)",
            method,
            path,
            query,
            principal,
            request_id,
        )
        .await;
    }
    if *method != Method::POST || path != "/api/v4/agents/memory/search" {
        return None;
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = tenant_id_str(principal);
    let parsed = match parse_json_body(body, headers, false, false, Some(&["query", "top_k"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let query = match optional_str(&parsed, "query", "", Some(500)) {
        Ok(q) => q,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    if query.is_empty() {
        return Some(v4_bad_request(
            method,
            "query is required",
            path,
            request_id,
        ));
    }
    let raw_top_k: i64 = match parsed.get("top_k") {
        None | Some(Value::Null) => MEMORY_SEARCH_TOP_K_DEFAULT,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .filter(|&v| v != 0)
            .unwrap_or(MEMORY_SEARCH_TOP_K_DEFAULT),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&v| v != 0)
            .unwrap_or(MEMORY_SEARCH_TOP_K_DEFAULT),
        _ => MEMORY_SEARCH_TOP_K_DEFAULT,
    };
    let top_k = raw_top_k.clamp(MEMORY_SEARCH_TOP_K_MIN, MEMORY_SEARCH_TOP_K_MAX) as usize;

    let query_tokens = memory_tokenize(&query);
    if query_tokens.is_empty() {
        let results = "No valid search terms after tokenization.";
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "results": results, "count": results.chars().count() }),
            request_id,
        ));
    }

    let mut memories: Vec<Map<String, Value>> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();

    if can_read_personal_flat_memories(routes, owner_id, &tenant_id) {
        let data_dir = routes.data_dir();
        let project_root = routes.project_root();
        let bg_routes = NativeRoutes::with_store(routes.store_arc())
            .with_data_dir(data_dir.clone())
            .with_project_root(project_root.clone());
        let flat_res = crate::spawn_blocking(move || {
            run_storage_migrations_once(&data_dir, &project_root);
            crate::routes::memory::load_eligible_flat_memories(&bg_routes, None)
        })
        .await;
        match flat_res {
            Ok(Some(flat)) => {
                for mem in flat {
                    if let Some(id) = mem.get("id").and_then(Value::as_str) {
                        by_id.insert(id.to_owned(), memories.len());
                    }
                    memories.push(mem);
                }
            }
            Ok(None) | Err(_) => {
                return Some(v4_internal_error(
                    method,
                    "Failed to load eligible memories",
                    path,
                    request_id,
                ));
            }
        }
    }

    match load_owner_storage_memories(routes, owner_id, &tenant_id).await {
        Ok(storage_mems) => {
            for mem in storage_mems {
                if let Some(id) = mem.get("id").and_then(Value::as_str) {
                    if by_id.contains_key(id) {
                        continue;
                    }
                    by_id.insert(id.to_owned(), memories.len());
                }
                memories.push(mem);
            }
        }
        Err(err) if !can_read_personal_flat_memories(routes, owner_id, &tenant_id) => {
            return Some(v4_storage_problem(method, &err, path, request_id, false));
        }
        Err(_) => {}
    }

    if memories.is_empty() {
        let results = "No memories found. You have no accumulated memories yet.";
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "results": results, "count": results.chars().count() }),
            request_id,
        ));
    }

    let doc_texts: Vec<String> = memories
        .iter()
        .map(|m| memory_document_text(m, true))
        .collect();
    let ranked = bm25_rank(&query_tokens, &doc_texts);
    let relevant: Vec<&Map<String, Value>> = ranked
        .into_iter()
        .filter(|(_, sc)| *sc > 0.0)
        .map(|(idx, _)| &memories[idx])
        .collect();

    let results = if relevant.is_empty() {
        format!("No memories matched query \"{query}\".")
    } else {
        format_memory_matches(&relevant, top_k)
    };
    let count = results.chars().count();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "results": results, "count": count }),
        request_id,
    ))
}
