//! Native Rust handlers for durable My Context, legacy Profile compatibility,
//! and Owner Memory search/explain endpoints (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-memory/src/{profile,owner_memory}.rs`):
//! - `GET` / `HEAD` / `PUT` / `POST` `/api/v4/context`
//! - `PUT` / `DELETE` `/api/v4/context/{item_id}`
//! - `POST` `/api/v4/context/changes/{change_id}/undo`
//! - `GET` / `HEAD` / `PUT` `/api/v4/profile`
//! - `POST` `/api/v4/profile/pending/{pending_id}`
//! - `GET` / `HEAD` `/api/v4/owner-memory`
//! - `GET` / `HEAD` `/api/v4/owner-memory/{item_id}` (falls through when
//!   `?conversation_id=` is non-empty so Python iterates Turn provenance)
//!
//! Dynamic fallthrough invariants:
//! - If `.tofu_user_context.json` is absent AND either legacy `.tofu_user_profile.md`
//!   is non-empty OR (`owner_id == 1` and root `memories/.tofu_user_context.json`
//!   exists), return `None` so Python executes its one-time legacy migration /
//!   open-mode inheritance audit cleanly.
//! - For `/api/v4/owner-memory*`, if legacy flat memory migration or nested YAML
//!   frontmatter is present, return `None` so Python handles it transparently.

use crate::auth::AuthContext;
use crate::routes::agents::{bm25_rank, memory_tokenize};
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::memory::{
    find_lesson_by_id, load_all_lesson_records, resolve_project_path, secret_findings,
    secret_refusal_message, utc_iso_micros_now, value_as_py_str, write_text_file_atomic,
    MEMORY_STATUS_REASONS,
};
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, sha256_hex, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_internal_error, v4_json_response,
    v4_native_runtime_unavailable, v4_not_found, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tofu_memory::contracts::{
    MEMORY_SEARCH_BODY_MAX_CHARS, MEMORY_SEARCH_QUERY_MAX_CHARS, MEMORY_SEARCH_TOP_K_DEFAULT,
    MEMORY_SEARCH_TOP_K_MAX, MEMORY_SEARCH_TOP_K_MIN, MEMORY_VERIFIED_BY_ACCEPTED_RESULT,
};

const CONTEXT_VERSION: i64 = 1;
const CONTEXT_TYPES: [&str; 4] = [
    "identity",
    "work_rule",
    "response_preference",
    "delegation_grant",
];
const CONTEXT_SOURCES: [&str; 3] = ["manual", "assistant", "legacy_migration"];
const CONTEXT_STATUSES: [&str; 3] = ["active", "superseded", "needs_confirmation"];
const CONTEXT_CHANGE_LIMIT: usize = 50;
const DEFAULT_HEADER: &str = "## Preferences";
const CLAIM_LEASE_SECONDS: f64 = 300.0;

const USER_PROFILE_FILE: &str = ".tofu_user_profile.md";
const USER_CONTEXT_FILE: &str = ".tofu_user_context.json";
const USER_CONTEXT_CHANGES_FILE: &str = ".tofu_user_context_changes.json";
const USER_PROFILE_PENDING_FILE: &str = ".tofu_user_profile_pending.json";

enum UserContextRoute {
    ContextCollection,
    ContextItem(String),
    ContextChangeUndo(String),
    Profile,
    ProfilePendingResolve(String),
    OwnerMemorySearch,
    OwnerMemoryExplain(String),
}

fn match_route(path: &str) -> Option<UserContextRoute> {
    if path == "/api/v4/context" {
        return Some(UserContextRoute::ContextCollection);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/context/changes/") {
        if let Some(raw_id) = rest.strip_suffix("/undo") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                let change_id = percent_decode_segment(raw_id)?;
                return Some(UserContextRoute::ContextChangeUndo(change_id));
            }
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/context/") {
        if !rest.is_empty() && !rest.contains('/') && rest != "changes" {
            let item_id = percent_decode_segment(rest)?;
            return Some(UserContextRoute::ContextItem(item_id));
        }
        return None;
    }
    if path == "/api/v4/profile" {
        return Some(UserContextRoute::Profile);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/profile/pending/") {
        if !rest.is_empty() && !rest.contains('/') {
            let pending_id = percent_decode_segment(rest)?;
            return Some(UserContextRoute::ProfilePendingResolve(pending_id));
        }
        return None;
    }
    if path == "/api/v4/owner-memory" {
        return Some(UserContextRoute::OwnerMemorySearch);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/owner-memory/") {
        if !rest.is_empty() && !rest.contains('/') {
            let item_id = percent_decode_segment(rest)?;
            return Some(UserContextRoute::OwnerMemoryExplain(item_id));
        }
        return None;
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        (method, match_route(path)),
        (
            &Method::PUT | &Method::POST,
            Some(UserContextRoute::ContextCollection)
        ) | (
            &Method::PUT | &Method::DELETE,
            Some(UserContextRoute::ContextItem(_))
        ) | (&Method::POST, Some(UserContextRoute::ContextChangeUndo(_)))
            | (&Method::PUT, Some(UserContextRoute::Profile))
            | (
                &Method::POST,
                Some(UserContextRoute::ProfilePendingResolve(_))
            )
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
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
    match match_route(path)? {
        UserContextRoute::ContextCollection => match *method {
            Method::GET | Method::HEAD => {
                handle_get_context(routes, method, path, headers, principal, request_id).await
            }
            Method::PUT => {
                handle_put_context(routes, method, path, headers, body, principal, request_id).await
            }
            Method::POST => {
                handle_create_context_item(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        UserContextRoute::ContextItem(item_id) => match *method {
            Method::PUT => {
                handle_update_context_item(
                    routes, method, path, &item_id, headers, body, principal, request_id,
                )
                .await
            }
            Method::DELETE => {
                handle_delete_context_item(routes, method, path, &item_id, principal, request_id)
                    .await
            }
            _ => None,
        },
        UserContextRoute::ContextChangeUndo(change_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_undo_context_change(routes, method, path, &change_id, principal, request_id)
                .await
        }
        UserContextRoute::Profile => match *method {
            Method::GET | Method::HEAD => {
                handle_get_profile(routes, method, path, headers, principal, request_id).await
            }
            Method::PUT => {
                handle_put_profile(routes, method, path, headers, body, principal, request_id).await
            }
            _ => None,
        },
        UserContextRoute::ProfilePendingResolve(pending_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_resolve_profile_pending(
                routes,
                method,
                path,
                &pending_id,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
        UserContextRoute::OwnerMemorySearch => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_owner_memory_search(routes, method, path, query, headers, principal, request_id)
                .await
        }
        UserContextRoute::OwnerMemoryExplain(item_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_owner_memory_explain(
                routes, method, path, &item_id, query, headers, principal, request_id,
            )
            .await
        }
    }
}

// ── Scope & Path Resolution ───────────────────────────────────────────

fn sanitize_scope(scope: &str) -> String {
    let s = scope.trim();
    if s.is_empty() {
        return String::new();
    }
    let digest = &sha256_hex(s.as_bytes())[..16];
    let safe: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if safe.is_empty() {
        digest.to_owned()
    } else {
        format!("{safe}_{digest}")
    }
}

fn scoped_file(data_dir: &Path, scope: &str, filename: &str) -> PathBuf {
    let base = data_dir.join("memories");
    let sid = sanitize_scope(scope);
    if sid.is_empty() {
        base.join(filename)
    } else {
        base.join("profiles").join(sid).join(filename)
    }
}

fn context_path(data_dir: &Path, scope: &str) -> PathBuf {
    scoped_file(data_dir, scope, USER_CONTEXT_FILE)
}

fn profile_path(data_dir: &Path, scope: &str) -> PathBuf {
    scoped_file(data_dir, scope, USER_PROFILE_FILE)
}

fn context_changes_path(data_dir: &Path, scope: &str) -> PathBuf {
    scoped_file(data_dir, scope, USER_CONTEXT_CHANGES_FILE)
}

fn pending_path(data_dir: &Path, scope: &str) -> PathBuf {
    scoped_file(data_dir, scope, USER_PROFILE_PENDING_FILE)
}

fn context_scope_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn short_id(prefix: &str, n: usize) -> String {
    let bytes = n.div_ceil(2);
    let hex = random_hex(bytes).unwrap_or_else(|_| sha256_hex(utc_iso_micros_now().as_bytes()));
    format!("{prefix}{}", &hex[..n.min(hex.len())])
}

// ── Context Normalization & Markdown Projections ──────────────────────

fn clean_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(other) => value_as_py_str(Some(other)).trim().to_owned(),
    }
}

fn scalar_map(val: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(obj)) = val {
        for (k, v) in obj {
            if v.is_null() || v.is_string() || v.is_number() || v.is_boolean() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

fn lifecycle_fields(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut fields = Map::new();
    let status = clean_text(raw.get("status"));
    if !status.is_empty() {
        let final_status = if CONTEXT_STATUSES.contains(&status.as_str()) {
            status
        } else {
            "needs_confirmation".to_owned()
        };
        fields.insert("status".to_owned(), Value::String(final_status));
    }
    let reason = clean_text(raw.get("status_reason"));
    if MEMORY_STATUS_REASONS.contains(&reason.as_str()) {
        fields.insert("status_reason".to_owned(), Value::String(reason));
    }
    for key in ["superseded_by", "provenance"] {
        let m = scalar_map(raw.get(key));
        if !m.is_empty() {
            fields.insert(key.to_owned(), Value::Object(m));
        }
    }
    fields
}

fn is_active_context_item(item: &Map<String, Value>) -> bool {
    match item.get("status") {
        None => true,
        Some(Value::String(s)) => s == "active",
        _ => false,
    }
}

fn with_server_lifecycle(
    mut item: Map<String, Value>,
    stored: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    if let Some(st) = stored {
        if let Some(prov) = st.get("provenance") {
            item.insert("provenance".to_owned(), prov.clone());
        }
        if st.contains_key("status") {
            item.insert("status".to_owned(), Value::String("active".to_owned()));
        }
    }
    item
}

fn normalize_context_item(
    raw: &Value,
    source_default: &str,
    now: Option<&str>,
    keep_lifecycle: bool,
) -> Result<Option<Map<String, Value>>, String> {
    let Some(obj) = raw.as_object() else {
        return Err("Each context item must be an object".to_owned());
    };
    let item_type = clean_text(obj.get("type"));
    if !CONTEXT_TYPES.contains(&item_type.as_str()) {
        let label = if item_type.is_empty() {
            "(empty)"
        } else {
            item_type.as_str()
        };
        return Err(format!("Unsupported context type: {label}"));
    }
    let mut source = clean_text(obj.get("source"));
    if source.is_empty() {
        source = source_default.to_owned();
    }
    if !CONTEXT_SOURCES.contains(&source.as_str()) {
        source = if CONTEXT_SOURCES.contains(&source_default) {
            source_default.to_owned()
        } else {
            "manual".to_owned()
        };
    }
    let stamp = now.map(str::to_owned).unwrap_or_else(utc_iso_micros_now);
    let id = {
        let existing = clean_text(obj.get("id"));
        if existing.is_empty() {
            short_id("ctx_", 16)
        } else {
            existing
        }
    };
    let created_at = {
        let c = clean_text(obj.get("created_at"));
        if c.is_empty() {
            stamp.clone()
        } else {
            c
        }
    };
    let updated_at = {
        let u = clean_text(obj.get("updated_at"));
        if u.is_empty() {
            stamp
        } else {
            u
        }
    };

    let mut item = Map::new();
    item.insert("id".to_owned(), Value::String(id));
    item.insert("type".to_owned(), Value::String(item_type.clone()));
    item.insert("source".to_owned(), Value::String(source));
    item.insert("created_at".to_owned(), Value::String(created_at));
    item.insert("updated_at".to_owned(), Value::String(updated_at));

    if item_type == "work_rule" {
        let condition = clean_text(obj.get("condition"));
        let action = clean_text(obj.get("action"));
        if condition.is_empty() || action.is_empty() {
            return Err("A work rule requires both condition and action".to_owned());
        }
        item.insert("condition".to_owned(), Value::String(condition));
        item.insert("action".to_owned(), Value::String(action));
    } else {
        let text = clean_text(obj.get("text"));
        if text.is_empty() {
            return Ok(None);
        }
        item.insert("text".to_owned(), Value::String(text));
    }
    if keep_lifecycle {
        for (k, v) in lifecycle_fields(obj) {
            item.insert(k, v);
        }
    }
    Ok(Some(item))
}

fn context_markdown(items: &[Map<String, Value>]) -> String {
    let mut work_rules = Vec::new();
    let mut prefs = Vec::new();
    let mut identities = Vec::new();
    let mut grants = Vec::new();

    for item in items {
        if !is_active_context_item(item) {
            continue;
        }
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        match item_type {
            "work_rule" => {
                let cond = item
                    .get("condition")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let act = item
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                work_rules.push(format!("- WHEN: {cond}\n  DO: {act}"));
            }
            "response_preference" => {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    prefs.push(format!("- {}", t.trim()));
                }
            }
            "identity" => {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    identities.push(format!("- {}", t.trim()));
                }
            }
            "delegation_grant" => {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    grants.push(format!("- {}", t.trim()));
                }
            }
            _ => {}
        }
    }

    let mut sections = Vec::new();
    for (label, group) in [
        ("Work rules", work_rules),
        ("Response preferences", prefs),
        ("About the user", identities),
        ("Delegation grants", grants),
    ] {
        if !group.is_empty() {
            sections.push(format!("## {label}\n{}", group.join("\n")));
        }
    }
    sections.join("\n\n").trim().to_owned()
}

fn context_char_count(items: &[Map<String, Value>]) -> usize {
    context_markdown(items).chars().count()
}

fn legacy_markdown(items: &[Map<String, Value>]) -> String {
    let active: Vec<&Map<String, Value>> =
        items.iter().filter(|i| is_active_context_item(i)).collect();
    let mut sections = Vec::new();
    let prefs: Vec<String> = active
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("response_preference"))
        .map(|i| format!("- {}", i.get("text").and_then(Value::as_str).unwrap_or("")))
        .collect();
    let identities: Vec<String> = active
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("identity"))
        .map(|i| format!("- {}", i.get("text").and_then(Value::as_str).unwrap_or("")))
        .collect();
    let rules: Vec<String> = active
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("work_rule"))
        .map(|i| {
            format!(
                "- When {} → {}",
                i.get("condition").and_then(Value::as_str).unwrap_or(""),
                i.get("action").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect();
    if !prefs.is_empty() {
        sections.push(format!("## Preferences\n{}", prefs.join("\n")));
    }
    if !identities.is_empty() {
        sections.push(format!("## About the user\n{}", identities.join("\n")));
    }
    if !rules.is_empty() {
        sections.push(format!("## Work rules\n{}", rules.join("\n")));
    }
    sections.join("\n\n").trim().to_owned()
}

fn parse_legacy_items(body: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut current_header = String::new();
    for raw in body.lines() {
        let mut s = raw.trim();
        if s.is_empty() {
            continue;
        }
        if s.starts_with('#') {
            current_header = s.trim_start_matches('#').trim().to_owned();
            continue;
        }
        if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest.trim();
        }
        items.push(json!({"header": current_header, "text": s}));
    }
    items
}

fn serialize_legacy_items(items: &[Value]) -> String {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for it in items {
        let Some(obj) = it.as_object() else {
            continue;
        };
        let header = obj
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_start_matches(['-', '*'])
            .trim()
            .to_owned();
        if text.is_empty() {
            continue;
        }
        if !groups.contains_key(&header) {
            order.push(header.clone());
        }
        groups.entry(header).or_default().push(text);
    }
    let mut out = Vec::new();
    for header in order {
        if !header.is_empty() {
            out.push(format!("## {header}"));
        }
        if let Some(list) = groups.get(&header) {
            for t in list {
                out.push(format!("- {t}"));
            }
        }
        out.push(String::new());
    }
    out.join("\n").trim().to_owned()
}

fn legacy_items_to_context(items: &[Value]) -> Vec<Value> {
    let stamp = utc_iso_micros_now();
    let mut out = Vec::new();
    for raw in items {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let text = clean_text(obj.get("text"));
        if text.is_empty() {
            continue;
        }
        let header = clean_text(obj.get("header"));
        let item_type = if header.is_empty() || header.eq_ignore_ascii_case("preferences") {
            "response_preference"
        } else {
            "identity"
        };
        let id = {
            let existing = clean_text(obj.get("id"));
            if existing.is_empty() {
                short_id("ctx_", 16)
            } else {
                existing
            }
        };
        let source = {
            let s = clean_text(obj.get("source"));
            if s.is_empty() {
                "manual".to_owned()
            } else {
                s
            }
        };
        let created_at = {
            let c = clean_text(obj.get("created_at"));
            if c.is_empty() {
                stamp.clone()
            } else {
                c
            }
        };
        let mut row = Map::new();
        row.insert("id".to_owned(), Value::String(id));
        row.insert("type".to_owned(), Value::String(item_type.to_owned()));
        row.insert("text".to_owned(), Value::String(text));
        row.insert("source".to_owned(), Value::String(source));
        row.insert("created_at".to_owned(), Value::String(created_at));
        row.insert("updated_at".to_owned(), Value::String(stamp.clone()));
        out.push(Value::Object(row));
    }
    out
}

fn valid_doc(data: &Value) -> Option<Map<String, Value>> {
    let obj = data.as_object()?;
    let raw_items = obj.get("items")?.as_array()?;
    let held = match obj.get("inactive_items") {
        None => &[][..],
        Some(Value::Array(a)) => a.as_slice(),
        Some(_) => return None,
    };

    let mut items = Vec::new();
    let mut inactive = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (raw, from_held) in raw_items
        .iter()
        .map(|r| (r, false))
        .chain(held.iter().map(|r| (r, true)))
    {
        let Ok(maybe_item) = normalize_context_item(raw, "manual", None, true) else {
            return None;
        };
        let Some(mut item) = maybe_item else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !seen.insert(id) {
            let new_id = short_id("ctx_", 16);
            seen.insert(new_id.clone());
            item.insert("id".to_owned(), Value::String(new_id));
        }
        if from_held && is_active_context_item(&item) {
            item.insert(
                "status".to_owned(),
                Value::String("needs_confirmation".to_owned()),
            );
        }
        if is_active_context_item(&item) {
            items.push(Value::Object(item));
        } else {
            inactive.push(Value::Object(item));
        }
    }

    let mut doc = Map::new();
    doc.insert("version".to_owned(), json!(CONTEXT_VERSION));
    doc.insert("items".to_owned(), Value::Array(items));
    doc.insert("inactive_items".to_owned(), Value::Array(inactive));
    if let Some(Value::Object(inh)) = obj.get("inherited") {
        doc.insert("inherited".to_owned(), Value::Object(inh.clone()));
    }
    Some(doc)
}

fn migrate_legacy_context(
    data_dir: &Path,
    scope: &str,
    body: &str,
    cpath: &Path,
) -> Option<Map<String, Value>> {
    let _ = data_dir;
    let now = utc_iso_micros_now();
    let mut items: Vec<Value> = Vec::new();
    for entry in parse_legacy_items(body) {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let header = obj.get("header").and_then(Value::as_str).unwrap_or("");
        let text = obj.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let raw = match header {
            "About the user" => json!({"type": "identity", "text": text}),
            "Work rules" => {
                let (condition, action) = text
                    .split_once('→')
                    .map(|(c, a)| (c.trim(), a.trim()))
                    .unwrap_or(("", text));
                json!({"type": "work_rule", "condition": condition, "action": action})
            }
            _ => json!({"type": "response_preference", "text": text}),
        };
        if let Ok(Some(item)) = normalize_context_item(&raw, "legacy_migration", Some(&now), true) {
            items.push(Value::Object(item));
        }
    }
    let doc = json!({
        "version": CONTEXT_VERSION,
        "items": items,
        "inactive_items": [],
    });
    let _ = scope;
    let _ = write_json_pretty_atomic(cpath, &doc);
    valid_doc(&doc)
}

fn inherit_context_doc(root: &Map<String, Value>) -> Map<String, Value> {
    let now = utc_iso_micros_now();
    let mut items: Vec<Value> = Vec::new();
    for raw in root
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let mut copy = raw.clone();
        if let Some(obj) = copy.as_object_mut() {
            obj.remove("id");
            obj.insert(
                "source".to_owned(),
                Value::String("legacy_migration".to_owned()),
            );
        }
        if let Ok(Some(item)) = normalize_context_item(&copy, "legacy_migration", Some(&now), true)
        {
            items.push(Value::Object(item));
        }
    }
    let mut doc = Map::new();
    doc.insert("version".to_owned(), json!(CONTEXT_VERSION));
    doc.insert("items".to_owned(), Value::Array(items));
    doc.insert("inactive_items".to_owned(), Value::Array(Vec::new()));
    doc
}

fn empty_context_doc() -> Map<String, Value> {
    let mut empty = Map::new();
    empty.insert("version".to_owned(), json!(CONTEXT_VERSION));
    empty.insert("items".to_owned(), Value::Array(Vec::new()));
    empty.insert("inactive_items".to_owned(), Value::Array(Vec::new()));
    empty
}

/// Load a user's My Context document from disk, performing one-time legacy
/// markdown migration or open-mode owner inheritance natively in Rust.
fn load_context_doc(data_dir: &Path, owner_id: i64) -> Map<String, Value> {
    let scope = owner_id.to_string();
    let cpath = context_path(data_dir, &scope);
    match read_regular_nofollow_to_string_bounded(&cpath, crate::MAX_NATIVE_JSON_BODY_BYTES) {
        Ok(raw) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(doc) = valid_doc(&parsed) {
                    return doc;
                }
            }
        }
        Err(BoundedReadError::NotFound) => {}
        Err(_) => return empty_context_doc(),
    }
    // Migrate a legacy markdown mirror into the structured document once.
    let ppath = profile_path(data_dir, &scope);
    match read_regular_nofollow_to_string_bounded(&ppath, crate::MAX_NATIVE_JSON_BODY_BYTES) {
        Ok(legacy) => {
            if !legacy.trim().is_empty() {
                if let Some(doc) = migrate_legacy_context(data_dir, &scope, &legacy, &cpath) {
                    return doc;
                }
            }
        }
        Err(BoundedReadError::NotFound) => {}
        Err(_) => return empty_context_doc(),
    }
    // Open-mode inheritance: owner 1 starts from the server root context.
    if owner_id == 1 {
        let root_ctx = context_path(data_dir, "");
        if let Ok(raw) =
            read_regular_nofollow_to_string_bounded(&root_ctx, crate::MAX_NATIVE_JSON_BODY_BYTES)
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if let Some(root_doc) = valid_doc(&parsed) {
                    let inherited = inherit_context_doc(&root_doc);
                    if let Some(doc) = valid_doc(&Value::Object(inherited.clone())) {
                        let _ = write_json_pretty_atomic(&cpath, &Value::Object(inherited));
                        return doc;
                    }
                }
            }
        }
    }
    empty_context_doc()
}

fn write_json_pretty_atomic(path: &Path, val: &Value) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(val)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    write_text_file_atomic(path, &format!("{text}\n"), false)
}

fn write_legacy_mirror(data_dir: &Path, scope: &str, items: &[Map<String, Value>]) {
    let ppath = profile_path(data_dir, scope);
    let body = legacy_markdown(items);
    if body.is_empty() {
        let _ = std::fs::remove_file(&ppath);
        return;
    }
    let _ = write_text_file_atomic(&ppath, &format!("{body}\n"), false);
}

fn append_context_change(
    data_dir: &Path,
    scope: &str,
    operation: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> String {
    let path = context_changes_path(data_dir, scope);
    let change_id = short_id("chg_", 16);
    let mut changes: Vec<Value> =
        match read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
            Ok(t) => serde_json::from_str::<Value>(&t)
                .ok()
                .and_then(|v| v.get("changes").and_then(Value::as_array).cloned())
                .unwrap_or_default(),
            Err(BoundedReadError::NotFound) => Vec::new(),
            Err(_) => return change_id,
        };
    let item_id = after
        .or(before)
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    changes.push(json!({
        "id": change_id,
        "operation": operation,
        "item_id": item_id,
        "before": before.cloned().unwrap_or(Value::Null),
        "after": after.cloned().unwrap_or(Value::Null),
        "created_at": utc_iso_micros_now(),
        "undone_at": "",
    }));
    if changes.len() > CONTEXT_CHANGE_LIMIT {
        let drop_n = changes.len() - CONTEXT_CHANGE_LIMIT;
        changes.drain(0..drop_n);
    }
    let _ = write_json_pretty_atomic(&path, &json!({"version": 1, "changes": changes}));
    change_id
}

fn item_text_for_scan(item: Option<&Map<String, Value>>) -> String {
    let Some(item) = item else {
        return String::new();
    };
    if item.get("type").and_then(Value::as_str) == Some("work_rule") {
        let c = item.get("condition").and_then(Value::as_str).unwrap_or("");
        let a = item.get("action").and_then(Value::as_str).unwrap_or("");
        format!("{c}\n{a}")
    } else {
        item.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    }
}

enum SaveContextErr {
    Validation(String),
    Io(String),
}

fn save_context_items_locked(
    data_dir: &Path,
    owner_id: i64,
    items_val: &Value,
    source_default: &str,
) -> Result<Map<String, Value>, SaveContextErr> {
    let Some(raw_items) = items_val.as_array() else {
        return Err(SaveContextErr::Validation(
            "items must be a list".to_owned(),
        ));
    };
    let current_doc = load_context_doc(data_dir, owner_id);
    let previous: Vec<Map<String, Value>> = current_doc
        .get("items")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let current_inactive: Vec<Map<String, Value>> = current_doc
        .get("inactive_items")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    let mut stored: HashMap<String, Map<String, Value>> = HashMap::new();
    for item in previous.iter().chain(current_inactive.iter()) {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            stored.insert(id.to_owned(), item.clone());
        }
    }

    let stamp = utc_iso_micros_now();
    let mut normalized: Vec<Map<String, Value>> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut written = Map::new();

    for raw in raw_items {
        let maybe_item = normalize_context_item(raw, source_default, Some(&stamp), false)
            .map_err(SaveContextErr::Validation)?;
        let Some(item) = maybe_item else {
            continue;
        };
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !seen.insert(id.clone()) {
            return Err(SaveContextErr::Validation(format!(
                "Duplicate context id: {id}"
            )));
        }
        let prev = stored.get(&id);
        let new_text = item_text_for_scan(Some(&item));
        if new_text != item_text_for_scan(prev) {
            written.insert(id.clone(), Value::String(new_text));
        }
        normalized.push(with_server_lifecycle(item, prev));
    }

    let findings = secret_findings(&written);
    if !findings.is_empty() {
        return Err(SaveContextErr::Validation(secret_refusal_message(
            &findings,
        )));
    }

    let chars = context_char_count(&normalized);
    let inactive: Vec<Value> = current_inactive
        .into_iter()
        .filter(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .is_none_or(|id| !seen.contains(id))
        })
        .map(Value::Object)
        .collect();

    let mut doc = Map::new();
    doc.insert("version".to_owned(), json!(CONTEXT_VERSION));
    doc.insert(
        "items".to_owned(),
        Value::Array(normalized.iter().cloned().map(Value::Object).collect()),
    );
    let has_inactive = !inactive.is_empty();
    doc.insert("inactive_items".to_owned(), Value::Array(inactive));
    let has_inherited = if let Some(inh) = current_doc.get("inherited") {
        doc.insert("inherited".to_owned(), inh.clone());
        true
    } else {
        false
    };

    let deleted: Vec<Value> = previous
        .into_iter()
        .filter(|old| {
            old.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty() && !seen.contains(id))
        })
        .map(Value::Object)
        .collect();

    let scope = owner_id.to_string();
    let cpath = context_path(data_dir, &scope);
    let should_write = !normalized.is_empty() || has_inactive || has_inherited;
    if should_write {
        write_json_pretty_atomic(&cpath, &Value::Object(doc))
            .map_err(|e| SaveContextErr::Io(e.to_string()))?;
    } else if cpath.is_file() {
        let _ = std::fs::remove_file(&cpath);
    }
    write_legacy_mirror(data_dir, &scope, &normalized);
    for old in &deleted {
        append_context_change(data_dir, &scope, "delete", Some(old), None);
    }

    let mut out = Map::new();
    out.insert("saved".to_owned(), Value::Bool(true));
    out.insert(
        "items".to_owned(),
        Value::Array(normalized.into_iter().map(Value::Object).collect()),
    );
    out.insert("chars".to_owned(), json!(chars));
    Ok(out)
}

// ── Context Endpoints ─────────────────────────────────────────────────

async fn handle_get_context(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let data_dir = routes.data_dir();
    let Ok(status) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let doc = load_context_doc(&data_dir, owner_id);
        let items_vec: Vec<Map<String, Value>> = doc
            .get("items")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let chars = context_char_count(&items_vec);
        json!({
            "version": CONTEXT_VERSION,
            "items": doc.get("items").cloned().unwrap_or_else(|| json!([])),
            "inactive_items": doc.get("inactive_items").cloned().unwrap_or_else(|| json!([])),
            "chars": chars,
        })
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to read user context",
            path,
            request_id,
        ));
    };

    Some(v4_conditional_read_response(
        method, headers, &status, request_id,
    ))
}

async fn handle_put_context(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["items"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let items_val = parsed.get("items").cloned().unwrap_or(Value::Null);
    let data_dir = routes.data_dir();
    let Ok(res) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        save_context_items_locked(&data_dir, owner_id, &items_val, "manual")
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to save user context",
            path,
            request_id,
        ));
    };

    match res {
        Ok(map) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &Value::Object(map),
            request_id,
        )),
        Err(SaveContextErr::Validation(msg)) => {
            Some(v4_bad_request(method, &msg, path, request_id))
        }
        Err(SaveContextErr::Io(msg)) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

async fn handle_create_context_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "id",
            "type",
            "source",
            "created_at",
            "updated_at",
            "condition",
            "action",
            "text",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let data_dir = routes.data_dir();
    let Ok(res) = crate::spawn_blocking(move || -> Result<Value, SaveContextErr> {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let doc = load_context_doc(&data_dir, owner_id);
        let mut raw_obj = parsed;
        raw_obj.insert("source".to_owned(), Value::String("manual".to_owned()));
        let maybe_item = normalize_context_item(&Value::Object(raw_obj), "manual", None, false)
            .map_err(SaveContextErr::Validation)?;
        let Some(item) = maybe_item else {
            return Err(SaveContextErr::Validation(
                "Context text is required".to_owned(),
            ));
        };
        let mut combined = doc
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        combined.push(Value::Object(item.clone()));
        let mut saved =
            save_context_items_locked(&data_dir, owner_id, &Value::Array(combined), "manual")?;
        saved.insert("item".to_owned(), Value::Object(item));
        saved.insert("change_id".to_owned(), Value::String(String::new()));
        Ok(Value::Object(saved))
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to create context item",
            path,
            request_id,
        ));
    };

    match res {
        Ok(val) => Some(v4_json_response(
            method,
            StatusCode::CREATED,
            &val,
            request_id,
        )),
        Err(SaveContextErr::Validation(msg)) => {
            Some(v4_bad_request(method, &msg, path, request_id))
        }
        Err(SaveContextErr::Io(msg)) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

/// Promotes a recurring experience memory into a durable My Context `work_rule`
/// using the same locked single-authority writer as `POST /api/v4/context`.
pub(crate) fn add_promoted_work_rule(
    data_dir: &Path,
    owner_id: i64,
    condition: &str,
    action: &str,
) -> Result<Value, String> {
    let _guard = context_scope_mutex()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let doc = load_context_doc(data_dir, owner_id);
    let mut raw_obj = Map::new();
    raw_obj.insert("type".to_owned(), Value::String("work_rule".to_owned()));
    raw_obj.insert("source".to_owned(), Value::String("assistant".to_owned()));
    raw_obj.insert("condition".to_owned(), Value::String(condition.to_owned()));
    raw_obj.insert("action".to_owned(), Value::String(action.to_owned()));
    let maybe_item = normalize_context_item(&Value::Object(raw_obj), "assistant", None, false)?;
    let Some(item) = maybe_item else {
        return Err("Promoted work_rule requires non-empty condition and action".to_owned());
    };
    let mut combined = doc
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    combined.push(Value::Object(item.clone()));
    save_context_items_locked(data_dir, owner_id, &Value::Array(combined), "assistant").map_err(
        |err| match err {
            SaveContextErr::Validation(msg) | SaveContextErr::Io(msg) => msg,
        },
    )?;
    Ok(Value::Object(item))
}

async fn handle_update_context_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "id",
            "type",
            "source",
            "created_at",
            "updated_at",
            "condition",
            "action",
            "text",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let data_dir = routes.data_dir();
    let target_id = item_id.to_owned();

    enum UpdateCtxOutcome {
        Ok(Value),
        NotFound,
        Validation(String),
        Io(String),
    }

    let Ok(res) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let doc = load_context_doc(&data_dir, owner_id);
        let mut items = doc
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(idx) = items
            .iter()
            .position(|it| it.get("id").and_then(Value::as_str) == Some(target_id.as_str()))
        else {
            return UpdateCtxOutcome::NotFound;
        };
        let before = items[idx].as_object().cloned().unwrap_or_default();
        let mut merged = before.clone();
        for (k, v) in parsed {
            merged.insert(k, v);
        }
        if let Some(id_val) = before.get("id") {
            merged.insert("id".to_owned(), id_val.clone());
        }
        if let Some(c_val) = before.get("created_at") {
            merged.insert("created_at".to_owned(), c_val.clone());
        }
        merged.insert("updated_at".to_owned(), Value::String(utc_iso_micros_now()));
        let default_source = before
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("manual");
        let after =
            match normalize_context_item(&Value::Object(merged), default_source, None, false) {
                Ok(Some(item)) => with_server_lifecycle(item, Some(&before)),
                Ok(None) => {
                    return UpdateCtxOutcome::Validation("Context text is required".to_owned());
                }
                Err(msg) => return UpdateCtxOutcome::Validation(msg),
            };
        items[idx] = Value::Object(after.clone());
        match save_context_items_locked(&data_dir, owner_id, &Value::Array(items), "manual") {
            Ok(mut saved) => {
                saved.insert("item".to_owned(), Value::Object(after));
                saved.insert("change_id".to_owned(), Value::String(String::new()));
                UpdateCtxOutcome::Ok(Value::Object(saved))
            }
            Err(SaveContextErr::Validation(msg)) => UpdateCtxOutcome::Validation(msg),
            Err(SaveContextErr::Io(msg)) => UpdateCtxOutcome::Io(msg),
        }
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to update context item",
            path,
            request_id,
        ));
    };

    match res {
        UpdateCtxOutcome::Ok(val) => {
            Some(v4_json_response(method, StatusCode::OK, &val, request_id))
        }
        UpdateCtxOutcome::NotFound => Some(v4_not_found(
            method,
            "Context item not found",
            path,
            request_id,
        )),
        UpdateCtxOutcome::Validation(msg) => Some(v4_bad_request(method, &msg, path, request_id)),
        UpdateCtxOutcome::Io(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

async fn handle_delete_context_item(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let data_dir = routes.data_dir();
    let target_id = item_id.to_owned();

    enum DelCtxOutcome {
        Deleted,
        NotFound,
        Io(String),
    }

    let Ok(res) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut doc = load_context_doc(&data_dir, owner_id);
        let items = doc
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let remaining: Vec<Value> = items
            .iter()
            .filter(|it| it.get("id").and_then(Value::as_str) != Some(target_id.as_str()))
            .cloned()
            .collect();
        if remaining.len() < items.len() {
            return match save_context_items_locked(
                &data_dir,
                owner_id,
                &Value::Array(remaining),
                "manual",
            ) {
                Ok(_) => DelCtxOutcome::Deleted,
                Err(SaveContextErr::Validation(msg) | SaveContextErr::Io(msg)) => {
                    DelCtxOutcome::Io(msg)
                }
            };
        }
        let inactive = doc
            .get("inactive_items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let pending_idx = inactive.iter().position(|it| {
            it.get("id").and_then(Value::as_str) == Some(target_id.as_str())
                && it.get("status").and_then(Value::as_str) == Some("needs_confirmation")
        });
        let Some(idx) = pending_idx else {
            return DelCtxOutcome::NotFound;
        };
        let mut next_inactive = inactive;
        let removed = next_inactive.remove(idx);
        doc.insert("inactive_items".to_owned(), Value::Array(next_inactive));
        let scope = owner_id.to_string();
        if let Err(err) =
            write_json_pretty_atomic(&context_path(&data_dir, &scope), &Value::Object(doc))
        {
            return DelCtxOutcome::Io(err.to_string());
        }
        append_context_change(&data_dir, &scope, "delete", Some(&removed), None);
        DelCtxOutcome::Deleted
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to delete context item",
            path,
            request_id,
        ));
    };

    match res {
        DelCtxOutcome::Deleted => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"deleted": true}),
            request_id,
        )),
        DelCtxOutcome::NotFound => Some(v4_not_found(
            method,
            "Context item not found",
            path,
            request_id,
        )),
        DelCtxOutcome::Io(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

async fn handle_undo_context_change(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    change_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let data_dir = routes.data_dir();
    let target_change_id = change_id.to_owned();

    enum UndoOutcome {
        Ok(Value),
        NotFound,
        Conflict(String),
        Io(String),
    }

    let Ok(res) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let doc = load_context_doc(&data_dir, owner_id);
        let scope = owner_id.to_string();
        let chg_path = context_changes_path(&data_dir, &scope);
        let mut changes: Vec<Value> =
            read_regular_nofollow_to_string_bounded(&chg_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("changes").and_then(Value::as_array).cloned())
                .unwrap_or_default();
        let Some(pos) = changes
            .iter()
            .position(|c| c.get("id").and_then(Value::as_str) == Some(target_change_id.as_str()))
        else {
            return UndoOutcome::NotFound;
        };
        let change = changes[pos].as_object().cloned().unwrap_or_default();
        if change
            .get("undone_at")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return UndoOutcome::Ok(json!({"undone": true, "already_undone": true}));
        }
        let target_item_id = change.get("item_id").and_then(Value::as_str).unwrap_or("");
        let doc_items = doc
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let current = doc_items
            .iter()
            .find(|it| it.get("id").and_then(Value::as_str) == Some(target_item_id))
            .cloned()
            .unwrap_or(Value::Null);
        let expected = change.get("after").cloned().unwrap_or(Value::Null);
        if current != expected {
            return UndoOutcome::Conflict(
                "This context item changed after it was learned; refresh before undoing".to_owned(),
            );
        }
        let op = change
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("");
        let before = change.get("before").cloned().unwrap_or(Value::Null);
        let (next_items, restored) = if op == "create" {
            let next: Vec<Value> = doc_items
                .into_iter()
                .filter(|it| it.get("id").and_then(Value::as_str) != Some(target_item_id))
                .collect();
            (next, Value::Null)
        } else if op == "update" && !before.is_null() {
            let next: Vec<Value> = doc_items
                .into_iter()
                .map(|it| {
                    if it.get("id").and_then(Value::as_str) == Some(target_item_id) {
                        before.clone()
                    } else {
                        it
                    }
                })
                .collect();
            (next, before)
        } else if op == "delete" && !before.is_null() {
            let mut next = doc_items;
            next.push(before.clone());
            (next, before)
        } else {
            return UndoOutcome::Conflict("This context change cannot be undone".to_owned());
        };
        if let Some(obj) = changes[pos].as_object_mut() {
            obj.insert("undone_at".to_owned(), Value::String(utc_iso_micros_now()));
        }
        let mut saved = match save_context_items_locked(
            &data_dir,
            owner_id,
            &Value::Array(next_items),
            "manual",
        ) {
            Ok(s) => s,
            Err(SaveContextErr::Validation(msg) | SaveContextErr::Io(msg)) => {
                return UndoOutcome::Io(msg);
            }
        };
        if let Err(err) =
            write_json_pretty_atomic(&chg_path, &json!({"version": 1, "changes": changes}))
        {
            return UndoOutcome::Io(err.to_string());
        }
        saved.insert("undone".to_owned(), Value::Bool(true));
        saved.insert("item".to_owned(), restored);
        UndoOutcome::Ok(Value::Object(saved))
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to undo context change",
            path,
            request_id,
        ));
    };

    match res {
        UndoOutcome::Ok(val) => Some(v4_json_response(method, StatusCode::OK, &val, request_id)),
        UndoOutcome::NotFound => Some(v4_not_found(
            method,
            "Context change not found",
            path,
            request_id,
        )),
        UndoOutcome::Conflict(msg) => Some(v4_conflict(method, &msg, path, request_id)),
        UndoOutcome::Io(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

// ── Legacy Profile Endpoints ──────────────────────────────────────────

fn load_pending_public(data_dir: &Path, scope: &str) -> Vec<Value> {
    let ppath = pending_path(data_dir, scope);
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&ppath, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return Vec::new();
    };
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter_map(|v| {
            let Value::Object(obj) = v else {
                return None;
            };
            let cleaned: Map<String, Value> = obj
                .into_iter()
                .filter(|(k, _)| !k.starts_with("_resolution_"))
                .collect();
            Some(Value::Object(cleaned))
        })
        .collect()
}

async fn handle_get_profile(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let data_dir = routes.data_dir();
    let Ok(payload) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let doc = load_context_doc(&data_dir, owner_id);
        let items_vec: Vec<Map<String, Value>> = doc
            .get("items")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let body = legacy_markdown(&items_vec);
        let parsed_items = parse_legacy_items(&body);
        let chars = body.chars().count();
        let pending = load_pending_public(&data_dir, &owner_id.to_string());
        json!({
            "body": body,
            "items": parsed_items,
            "chars": chars,
            "pending": pending,
        })
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to read user profile",
            path,
            request_id,
        ));
    };

    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

fn save_profile_body_locked(data_dir: &Path, owner_id: i64, raw_body: &str) -> Map<String, Value> {
    let scope = owner_id.to_string();
    let ppath = profile_path(data_dir, &scope);
    let trimmed = raw_body.trim();
    let structured = if trimmed.is_empty() {
        Vec::new()
    } else {
        legacy_items_to_context(&parse_legacy_items(trimmed))
    };
    match save_context_items_locked(data_dir, owner_id, &Value::Array(structured), "manual") {
        Ok(mut res) => {
            res.insert(
                "path".to_owned(),
                Value::String(ppath.to_string_lossy().into_owned()),
            );
            res
        }
        Err(SaveContextErr::Validation(_) | SaveContextErr::Io(_)) => {
            let mut failed = Map::new();
            failed.insert(
                "path".to_owned(),
                Value::String(ppath.to_string_lossy().into_owned()),
            );
            failed.insert("chars".to_owned(), json!(trimmed.chars().count()));
            failed.insert("saved".to_owned(), Value::Bool(false));
            failed
        }
    }
}

async fn handle_put_profile(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["body", "items"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let raw_body = if let Some(Value::Array(arr)) = parsed.get("items") {
        serialize_legacy_items(arr)
    } else {
        match parsed.get("body") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        }
    };
    let data_dir = routes.data_dir();
    let Ok(res) = crate::spawn_blocking(move || {
        let _guard = context_scope_mutex()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut save_res = save_profile_body_locked(&data_dir, owner_id, &raw_body);
        let doc = load_context_doc(&data_dir, owner_id);
        let items_vec: Vec<Map<String, Value>> = doc
            .get("items")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let reparsed = parse_legacy_items(&legacy_markdown(&items_vec));
        save_res.insert("items".to_owned(), Value::Array(reparsed));
        Value::Object(save_res)
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to save user profile",
            path,
            request_id,
        ));
    };

    Some(v4_json_response(method, StatusCode::OK, &res, request_id))
}

fn json_bool_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn apply_new_preference_text(body: &str, text: &str, header: &str) -> Result<Option<String>, ()> {
    let cleaned = text.trim().trim_start_matches(['-', '*']).trim();
    if cleaned.is_empty() {
        return Err(());
    }
    let bullet = format!("- {cleaned}");
    if body.lines().any(|line| line.trim() == bullet) {
        return Ok(None);
    }
    let new_body = if body.is_empty() {
        format!("{header}\n{bullet}")
    } else if body.contains(header) {
        let mut out = Vec::new();
        let mut inserted = false;
        for ln in body.lines() {
            out.push(ln.to_owned());
            if !inserted && ln.trim() == header.trim() {
                out.push(bullet.clone());
                inserted = true;
            }
        }
        if !inserted {
            out.push(bullet);
        }
        out.join("\n")
    } else {
        format!("{body}\n\n{header}\n{bullet}")
    };
    Ok(Some(new_body))
}

async fn handle_resolve_profile_pending(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    pending_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["accept", "text"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let accept = json_bool_truthy(parsed.get("accept"));
    let edited_text = parsed
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let data_dir = routes.data_dir();
    let target_id = pending_id.to_owned();
    let now = now_seconds();

    enum PendingOutcome {
        Resolved(Value),
        NotFound,
        Busy,
        Error,
    }

    let Ok(res) = crate::spawn_blocking(move || {
        let scope = owner_id.to_string();
        let ppath = pending_path(&data_dir, &scope);
        let claim = short_id("", 16);

        enum ClaimState {
            Claimed(Map<String, Value>),
            NotFound,
            Busy,
        }

        let claim_res = update_json_file_atomic(
            &ppath,
            Value::Array(Vec::new()),
            true,
            |current| -> Result<(Option<Value>, ClaimState), String> {
                let Value::Array(mut arr) = current else {
                    return Err("pending profile store is not a list".to_owned());
                };
                for item in &mut arr {
                    let Some(obj) = item.as_object_mut() else {
                        continue;
                    };
                    if obj.get("id").and_then(Value::as_str) != Some(target_id.as_str()) {
                        continue;
                    }
                    let prior_claim = obj
                        .get("_resolution_claim")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let claimed_at = obj.get("_resolution_claimed_at").and_then(|v| {
                        v.as_f64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                    });
                    let claim_age = match claimed_at {
                        Some(ts) => now - ts,
                        None => {
                            if obj
                                .get("_resolution_claimed_at")
                                .is_some_and(|v| !v.is_null())
                            {
                                CLAIM_LEASE_SECONDS + 1.0
                            } else {
                                now
                            }
                        }
                    };
                    if prior_claim.is_some() && claim_age < CLAIM_LEASE_SECONDS {
                        return Ok((None, ClaimState::Busy));
                    }
                    obj.insert("_resolution_claim".to_owned(), Value::String(claim.clone()));
                    obj.insert("_resolution_claimed_at".to_owned(), json!(now));
                    let public: Map<String, Value> = obj
                        .iter()
                        .filter(|(k, _)| !k.starts_with("_resolution_"))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    return Ok((Some(Value::Array(arr)), ClaimState::Claimed(public)));
                }
                Ok((None, ClaimState::NotFound))
            },
        );

        let target = match claim_res {
            Ok(ClaimState::Claimed(t)) => t,
            Ok(ClaimState::NotFound) => return PendingOutcome::NotFound,
            Ok(ClaimState::Busy) => return PendingOutcome::Busy,
            Err(JsonFileError::Io(_) | JsonFileError::Corrupt(_) | JsonFileError::Mutator(_)) => {
                return PendingOutcome::Error;
            }
        };

        let mut save_res = Value::Null;
        if accept {
            let text = edited_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| target.get("text").and_then(Value::as_str))
                .unwrap_or("")
                .trim();
            let header = target
                .get("header")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_HEADER);
            let _guard = context_scope_mutex()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let doc = load_context_doc(&data_dir, owner_id);
            let items_vec: Vec<Map<String, Value>> = doc
                .get("items")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
                .unwrap_or_default();
            let cur_body = legacy_markdown(&items_vec);
            let applied = match apply_new_preference_text(&cur_body, text, header) {
                Err(()) => json!({"saved": false, "chars": cur_body.chars().count()}),
                Ok(None) => json!({
                    "saved": true,
                    "chars": cur_body.chars().count(),
                    "already_present": true,
                }),
                Ok(Some(new_body)) => {
                    let saved = save_profile_body_locked(&data_dir, owner_id, &new_body);
                    Value::Object(saved)
                }
            };
            if applied.get("saved") != Some(&Value::Bool(true)) {
                let _ = release_pending_claim(&ppath, &target_id, &claim);
                return PendingOutcome::Error;
            }
            save_res = applied;
        }

        let finalized = update_json_file_atomic(
            &ppath,
            Value::Array(Vec::new()),
            true,
            |current| -> Result<(Option<Value>, bool), String> {
                let Value::Array(arr) = current else {
                    return Err("pending profile store is not a list".to_owned());
                };
                let mut next = Vec::with_capacity(arr.len());
                let mut removed = false;
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        if obj.get("id").and_then(Value::as_str) == Some(target_id.as_str())
                            && obj.get("_resolution_claim").and_then(Value::as_str)
                                == Some(claim.as_str())
                        {
                            removed = true;
                            continue;
                        }
                    }
                    next.push(item);
                }
                if removed {
                    Ok((Some(Value::Array(next)), true))
                } else {
                    Ok((None, false))
                }
            },
        );
        match finalized {
            Ok(true) => PendingOutcome::Resolved(json!({
                "resolved": true,
                "accepted": accept,
                "profile": save_res,
            })),
            _ => PendingOutcome::Error,
        }
    })
    .await
    else {
        return Some(v4_internal_error(
            method,
            "Failed to resolve pending profile proposal",
            path,
            request_id,
        ));
    };

    match res {
        PendingOutcome::Resolved(val) => {
            Some(v4_json_response(method, StatusCode::OK, &val, request_id))
        }
        PendingOutcome::Busy => Some(v4_conflict(
            method,
            "Pending proposal is already being resolved",
            path,
            request_id,
        )),
        PendingOutcome::Error => Some(v4_internal_error(
            method,
            "Pending proposal could not be resolved",
            path,
            request_id,
        )),
        PendingOutcome::NotFound => Some(v4_not_found(
            method,
            "Pending proposal not found",
            path,
            request_id,
        )),
    }
}

fn release_pending_claim(ppath: &Path, pending_id: &str, claim: &str) -> Result<(), ()> {
    update_json_file_atomic(
        ppath,
        Value::Array(Vec::new()),
        true,
        |current| -> Result<(Option<Value>, ()), ()> {
            let Value::Array(mut arr) = current else {
                return Err(());
            };
            for item in &mut arr {
                let Some(obj) = item.as_object_mut() else {
                    continue;
                };
                if obj.get("id").and_then(Value::as_str) == Some(pending_id)
                    && obj.get("_resolution_claim").and_then(Value::as_str) == Some(claim)
                {
                    obj.remove("_resolution_claim");
                    obj.remove("_resolution_claimed_at");
                    return Ok((Some(Value::Array(arr)), ()));
                }
            }
            Ok((None, ()))
        },
    )
    .map_err(|_| ())
}

// ── Owner Memory Search & Explain ─────────────────────────────────────

fn round4(score: f64) -> f64 {
    (score * 10_000.0).round_ties_even() / 10_000.0
}

fn memory_trust_class(
    status: Option<&str>,
    source_class: Option<&str>,
    edited_source_class: Option<&str>,
    verified_by: Option<&str>,
) -> &'static str {
    let status = match status {
        Some(s) if !s.is_empty() => s,
        _ => "active",
    };
    if status == "disproved" || status == "superseded" {
        return "disproved";
    }
    if status != "active" {
        return "inferred";
    }
    if source_class == Some("owner_stated") {
        return "owner-stated";
    }
    if matches!(
        source_class,
        Some("owner_confirmed") | Some("legacy_import")
    ) || edited_source_class == Some("owner_stated")
        || verified_by == Some(MEMORY_VERIFIED_BY_ACCEPTED_RESULT)
    {
        return "verified";
    }
    "inferred"
}

fn context_item_source_class(item: &Map<String, Value>) -> String {
    if let Some(Value::Object(prov)) = item.get("provenance") {
        if let Some(sc) = prov.get("source_class") {
            let s = value_as_py_str(Some(sc));
            if !s.is_empty() && !matches!(sc, Value::Bool(false) | Value::Null) {
                return s;
            }
        }
    }
    match item.get("source").and_then(Value::as_str).unwrap_or("") {
        "manual" => "owner_stated".to_owned(),
        "assistant" => "agent_report".to_owned(),
        "legacy_migration" => "legacy_import".to_owned(),
        _ => "unrecorded".to_owned(),
    }
}

fn trust_for(status: &str, source_class: &str, provenance: &Map<String, Value>) -> &'static str {
    let edited = provenance
        .get("edited_source_class")
        .and_then(Value::as_str);
    let verified = provenance.get("verified_by").and_then(Value::as_str);
    memory_trust_class(Some(status), Some(source_class), edited, verified)
}

fn context_record(item: &Map<String, Value>, score: f64) -> Map<String, Value> {
    let provenance = item
        .get("provenance")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_owned();
    let source_class = context_item_source_class(item);
    let trust = trust_for(&status, &source_class, &provenance);
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut rec = Map::new();
    rec.insert("kind".to_owned(), json!("context"));
    rec.insert(
        "id".to_owned(),
        item.get("id").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert("type".to_owned(), Value::String(item_type.clone()));
    rec.insert("status".to_owned(), Value::String(status));
    rec.insert(
        "status_reason".to_owned(),
        item.get("status_reason")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "superseded_by".to_owned(),
        Value::Object(
            item.get("superseded_by")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    rec.insert("source_class".to_owned(), Value::String(source_class));
    rec.insert("trust".to_owned(), Value::String(trust.to_owned()));
    rec.insert("provenance".to_owned(), Value::Object(provenance));
    rec.insert(
        "created_at".to_owned(),
        item.get("created_at").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "updated_at".to_owned(),
        item.get("updated_at").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert("score".to_owned(), json!(round4(score)));
    if item_type == "work_rule" {
        rec.insert(
            "condition".to_owned(),
            item.get("condition").cloned().unwrap_or_else(|| json!("")),
        );
        rec.insert(
            "action".to_owned(),
            item.get("action").cloned().unwrap_or_else(|| json!("")),
        );
    } else {
        rec.insert(
            "text".to_owned(),
            item.get("text").cloned().unwrap_or_else(|| json!("")),
        );
    }
    rec
}

fn lesson_record(
    memory: &Map<String, Value>,
    score: f64,
    include_body: bool,
) -> Map<String, Value> {
    let provenance = memory
        .get("provenance")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let status = memory
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_owned();
    let source_class = provenance
        .get("source_class")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unrecorded")
        .to_owned();
    let trust = trust_for(&status, &source_class, &provenance);
    let supersedes = provenance
        .get("supersedes")
        .filter(|v| !v.is_null())
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();

    let mut rec_rows: Vec<(String, String)> = memory
        .get("recurrences")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), value_as_py_str(Some(v))))
                .collect()
        })
        .unwrap_or_default();
    rec_rows.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let recurrences: Vec<Value> = rec_rows
        .into_iter()
        .map(|(turn, at)| json!({"turn": turn, "at": at}))
        .collect();

    let sensitive = memory.get("sensitive") == Some(&Value::Bool(true));

    let mut rec = Map::new();
    rec.insert("kind".to_owned(), json!("lesson"));
    rec.insert(
        "id".to_owned(),
        memory.get("id").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "name".to_owned(),
        memory.get("name").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "description".to_owned(),
        memory
            .get("description")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "scope".to_owned(),
        memory.get("scope").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "tags".to_owned(),
        Value::Array(
            memory
                .get("tags")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    rec.insert("status".to_owned(), Value::String(status));
    rec.insert(
        "status_reason".to_owned(),
        memory
            .get("status_reason")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "superseded_by".to_owned(),
        Value::Object(
            memory
                .get("superseded_by")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    rec.insert("source_class".to_owned(), Value::String(source_class));
    rec.insert("trust".to_owned(), Value::String(trust.to_owned()));
    rec.insert("sensitive".to_owned(), Value::Bool(sensitive));
    rec.insert("provenance".to_owned(), Value::Object(provenance));
    rec.insert("supersedes".to_owned(), Value::String(supersedes));
    rec.insert("recurrences".to_owned(), Value::Array(recurrences));
    rec.insert(
        "created".to_owned(),
        memory.get("created").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "updated".to_owned(),
        memory.get("updated").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert("score".to_owned(), json!(round4(score)));
    if include_body {
        rec.insert(
            "body".to_owned(),
            memory.get("body").cloned().unwrap_or_else(|| json!("")),
        );
    }
    rec
}

fn context_text(item: &Map<String, Value>) -> String {
    if item.get("type").and_then(Value::as_str) == Some("work_rule") {
        let cond = item.get("condition").and_then(Value::as_str).unwrap_or("");
        let act = item.get("action").and_then(Value::as_str).unwrap_or("");
        format!("{cond} {act}")
    } else {
        item.get("text")
            .filter(|v| !v.is_null())
            .map(|v| value_as_py_str(Some(v)))
            .unwrap_or_default()
    }
}

fn lesson_doc_text(mem: &Map<String, Value>) -> String {
    let name = mem.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = mem.get("description").and_then(Value::as_str).unwrap_or("");
    let trigger = mem.get("trigger").and_then(Value::as_str).unwrap_or("");
    let mut parts: Vec<&str> = vec![name, desc, trigger];
    if let Some(Value::Array(tags)) = mem.get("tags") {
        for t in tags {
            if let Some(s) = t.as_str() {
                parts.push(s);
            }
        }
    }
    let body_prefix;
    if let Some(body) = mem
        .get("body")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        body_prefix = body
            .chars()
            .take(MEMORY_SEARCH_BODY_MAX_CHARS)
            .collect::<String>();
        parts.push(&body_prefix);
    }
    parts.join(" ")
}

fn record_summary(record: &Map<String, Value>) -> String {
    if record.get("kind").and_then(Value::as_str) == Some("lesson") {
        return record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    }
    if record.contains_key("condition") {
        let cond = record
            .get("condition")
            .and_then(Value::as_str)
            .unwrap_or("");
        let act = record.get("action").and_then(Value::as_str).unwrap_or("");
        return format!("When {cond} → {act}");
    }
    record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn parse_top_k_query(query: Option<&str>) -> Result<usize, String> {
    let Some(raw) = query_param(query, "top_k") else {
        return Ok(MEMORY_SEARCH_TOP_K_DEFAULT as usize);
    };
    let parsed = raw
        .parse::<i64>()
        .map_err(|_| "top_k must be an integer".to_owned())?;
    Ok(parsed.clamp(MEMORY_SEARCH_TOP_K_MIN, MEMORY_SEARCH_TOP_K_MAX) as usize)
}

async fn handle_owner_memory_search(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let q_str = query_param(query, "query").unwrap_or_default();
    if q_str.chars().count() > MEMORY_SEARCH_QUERY_MAX_CHARS {
        return Some(v4_bad_request(
            method,
            "query exceeds the 2,048-character limit",
            path,
            request_id,
        ));
    }
    let top_k = match parse_top_k_query(query) {
        Ok(k) => k,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    let q_owned = q_str.clone();

    let payload = crate::spawn_blocking(move || {
        let doc = {
            let _guard = context_scope_mutex()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            load_context_doc(&data_dir, owner_id)
        };
        let lessons_corpus =
            load_all_lesson_records(&data_dir, &project_path, MEMORY_SEARCH_BODY_MAX_CHARS)?;

        // Rank My Context items (identity=true for API route).
        let mut entries: Vec<Map<String, Value>> = Vec::new();
        for key in ["items", "inactive_items"] {
            if let Some(Value::Array(arr)) = doc.get(key) {
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        entries.push(obj.clone());
                    }
                }
            }
        }
        let mut ctx_scores = vec![0.0_f64; entries.len()];
        let q_tokens = if !q_owned.trim().is_empty() {
            memory_tokenize(&q_owned)
        } else {
            Vec::new()
        };
        if !q_tokens.is_empty() && !entries.is_empty() {
            let texts: Vec<String> = entries.iter().map(context_text).collect();
            for (idx, sc) in bm25_rank(&q_tokens, &texts) {
                ctx_scores[idx] = sc;
            }
        }
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by(|&a, &b| {
            ctx_scores[b]
                .total_cmp(&ctx_scores[a])
                .then_with(|| a.cmp(&b))
        });
        let mut ctx_active = Vec::new();
        let mut ctx_inactive = Vec::new();
        for idx in order {
            let rec = context_record(&entries[idx], ctx_scores[idx]);
            if rec.get("status").and_then(Value::as_str) == Some("active") {
                ctx_active.push(Value::Object(rec));
            } else {
                ctx_inactive.push(Value::Object(rec));
            }
        }
        let context_json = json!({
            "available": true,
            "reason": "",
            "items": ctx_active,
            "inactive_items": ctx_inactive,
            "withheld_identity": 0,
        });

        // Rank lessons (sensitive=true for API route; only score > 0 included).
        let mut lesson_active = Vec::new();
        let mut lesson_inactive = Vec::new();
        let mut total_matches = 0usize;
        if !q_tokens.is_empty() && !lessons_corpus.is_empty() {
            let texts: Vec<String> = lessons_corpus.iter().map(lesson_doc_text).collect();
            let ranked: Vec<(usize, f64)> = bm25_rank(&q_tokens, &texts)
                .into_iter()
                .filter(|(_, sc)| *sc > 0.0)
                .collect();
            total_matches = ranked.len();
            for (idx, sc) in ranked.into_iter().take(top_k) {
                let rec = lesson_record(&lessons_corpus[idx], sc, false);
                if rec.get("status").and_then(Value::as_str) == Some("active") {
                    lesson_active.push(Value::Object(rec));
                } else {
                    lesson_inactive.push(Value::Object(rec));
                }
            }
        }

        Some(json!({
            "query": q_owned,
            "context": context_json,
            "lessons": {
                "items": lesson_active,
                "inactive_items": lesson_inactive,
                "total_matches": total_matches,
                "sensitive_withheld": 0,
            },
        }))
    })
    .await
    .ok()
    .flatten();
    let Some(payload) = payload else {
        return Some(v4_native_runtime_unavailable(
            method,
            "Owner memory storage is unavailable for this operation.",
            path,
            request_id,
        ));
    };

    Some(v4_conditional_read_response(
        method, headers, &payload, request_id,
    ))
}

async fn handle_owner_memory_explain(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    item_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Err(detail) = parse_top_k_query(query) {
        return Some(v4_bad_request(method, &detail, path, request_id));
    }
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    let target_id = item_id.to_owned();

    enum ExplainOutcome {
        Found(Value),
        NotFound,
        Fallback,
    }

    let Ok(res) = crate::spawn_blocking(move || {
        let doc = {
            let _guard = context_scope_mutex()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            load_context_doc(&data_dir, owner_id)
        };

        let find_ctx = |id: &str| -> Option<Map<String, Value>> {
            for key in ["items", "inactive_items"] {
                if let Some(Value::Array(arr)) = doc.get(key) {
                    for it in arr {
                        if it.get("id").and_then(Value::as_str) == Some(id) {
                            return it.as_object().cloned();
                        }
                    }
                }
            }
            None
        };

        let mut resolved: HashMap<String, Option<Map<String, Value>>> = HashMap::new();
        let resolve_one = |id: &str,
                           cache: &mut HashMap<String, Option<Map<String, Value>>>|
         -> Result<Option<Map<String, Value>>, ()> {
            if let Some(hit) = cache.get(id) {
                return Ok(hit.clone());
            }
            let rec = if let Some(ctx_item) = find_ctx(id) {
                Some(context_record(&ctx_item, 0.0))
            } else {
                find_lesson_by_id(&data_dir, &project_path, id)?
                    .map(|mem| lesson_record(&mem, 0.0, true))
            };
            cache.insert(id.to_owned(), rec.clone());
            Ok(rec)
        };

        let Ok(maybe_rec) = resolve_one(&target_id, &mut resolved) else {
            return ExplainOutcome::Fallback;
        };
        let Some(record) = maybe_rec else {
            return ExplainOutcome::NotFound;
        };

        // Walk forward supersession chain.
        let mut seen_fwd: HashSet<String> = HashSet::new();
        seen_fwd.insert(target_id.clone());
        let mut curr: Option<Map<String, Value>> = Some(record.clone());
        while let Some(c) = curr {
            let nxt_id = c
                .get("superseded_by")
                .and_then(Value::as_object)
                .and_then(|m| m.get("item_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let Some(nid) = nxt_id else {
                break;
            };
            if !seen_fwd.insert(nid.to_owned()) {
                break;
            }
            let Ok(nxt) = resolve_one(nid, &mut resolved) else {
                return ExplainOutcome::Fallback;
            };
            curr = nxt;
        }

        // Walk backward lesson `supersedes` chain.
        if record.get("kind").and_then(Value::as_str) == Some("lesson") {
            let mut pred = record
                .get("supersedes")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut seen_back: HashSet<String> = HashSet::new();
            seen_back.insert(target_id.clone());
            while !pred.is_empty() && seen_back.insert(pred.clone()) {
                let Ok(earlier) = resolve_one(&pred, &mut resolved) else {
                    return ExplainOutcome::Fallback;
                };
                let Some(e) = earlier else {
                    break;
                };
                pred = e
                    .get("supersedes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }

        // Assemble `chain` & `supersedes` matching `build_explanation_chains`.
        let mut chain: Vec<Value> = Vec::new();
        let mut seen_chain: HashSet<String> = HashSet::new();
        seen_chain.insert(target_id.clone());
        let mut c_ref: Option<&Map<String, Value>> = Some(&record);
        while let Some(curr_rec) = c_ref {
            let Some(pointer) = curr_rec
                .get("superseded_by")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            else {
                break;
            };
            let mut succ: Option<&Map<String, Value>> = None;
            if let Some(tid) = pointer
                .get("item_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if seen_chain.insert(tid.to_owned()) {
                    succ = resolved.get(tid).and_then(|o| o.as_ref());
                }
            }
            let succ_json = match succ {
                Some(s) => json!({
                    "kind": s.get("kind").cloned().unwrap_or(Value::Null),
                    "id": s.get("id").cloned().unwrap_or(Value::Null),
                    "status": s.get("status").cloned().unwrap_or(Value::Null),
                    "trust": s.get("trust").cloned().unwrap_or(Value::Null),
                    "summary": record_summary(s),
                }),
                None => Value::Null,
            };
            chain.push(json!({
                "from": curr_rec.get("id").cloned().unwrap_or_else(|| json!("")),
                "status": curr_rec.get("status").cloned().unwrap_or_else(|| json!("")),
                "status_reason": curr_rec.get("status_reason").cloned().unwrap_or_else(|| json!("")),
                "pointer": Value::Object(pointer.clone()),
                "successor": succ_json,
            }));
            c_ref = succ;
        }

        let mut supersedes: Vec<Value> = Vec::new();
        if let Some(Value::Array(inactive_ctx)) = doc.get("inactive_items") {
            for item_val in inactive_ctx {
                let Some(item) = item_val.as_object() else {
                    continue;
                };
                let sup_id = item
                    .get("superseded_by")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("item_id"))
                    .and_then(Value::as_str);
                if sup_id == Some(target_id.as_str()) {
                    let rec = context_record(item, 0.0);
                    supersedes.push(json!({
                        "kind": "context",
                        "id": item.get("id").cloned().unwrap_or_else(|| json!("")),
                        "status": item.get("status").cloned().unwrap_or_else(|| json!("")),
                        "status_reason": item.get("status_reason").cloned().unwrap_or_else(|| json!("")),
                        "summary": record_summary(&rec),
                    }));
                }
            }
        }
        if record.get("kind").and_then(Value::as_str) == Some("lesson") {
            let mut pred = record
                .get("supersedes")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut seen_back: HashSet<String> = HashSet::new();
            seen_back.insert(target_id.clone());
            while !pred.is_empty() && seen_back.insert(pred.clone()) {
                let Some(Some(earlier)) = resolved.get(&pred) else {
                    break;
                };
                supersedes.push(json!({
                    "kind": "lesson",
                    "id": earlier.get("id").cloned().unwrap_or_else(|| json!("")),
                    "status": earlier.get("status").cloned().unwrap_or_else(|| json!("")),
                    "status_reason": earlier.get("status_reason").cloned().unwrap_or_else(|| json!("")),
                    "summary": record_summary(earlier),
                }));
                pred = earlier
                    .get("supersedes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }

        ExplainOutcome::Found(json!({
            "item": Value::Object(record),
            "chain": chain,
            "supersedes": supersedes,
            "used_in": Value::Null,
        }))
    })
    .await else {
        return Some(v4_internal_error(
            method,
            "Failed to explain owner memory item",
            path,
            request_id,
        ));
    };

    match res {
        ExplainOutcome::Found(val) => Some(v4_conditional_read_response(
            method, headers, &val, request_id,
        )),
        ExplainOutcome::NotFound => Some(v4_not_found(
            method,
            "Owner-memory item not found",
            path,
            request_id,
        )),
        ExplainOutcome::Fallback => Some(v4_native_runtime_unavailable(
            method,
            "Owner memory provenance is unavailable for this query.",
            path,
            request_id,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_scope_matches_tofu_memory_profile() {
        let s = sanitize_scope("1");
        assert!(s.starts_with("1_"));
        assert_eq!(s.len(), 2 + 16);
        assert_eq!(sanitize_scope(""), "");
    }

    #[test]
    fn legacy_markdown_and_parse_items_roundtrip() {
        let mut pref = Map::new();
        pref.insert("id".to_owned(), json!("ctx_1"));
        pref.insert("type".to_owned(), json!("response_preference"));
        pref.insert("text".to_owned(), json!("Keep answers concise"));
        let md = legacy_markdown(&[pref]);
        assert_eq!(md, "## Preferences\n- Keep answers concise");
        let parsed = parse_legacy_items(&md);
        assert_eq!(
            parsed,
            vec![json!({"header": "Preferences", "text": "Keep answers concise"})]
        );
    }

    #[tokio::test]
    async fn user_context_reads_reject_symlinks_and_oversized_files() {
        use crate::routes::{ApiStoragePort, RouteStorageError};
        use std::sync::Arc;

        struct DummyCtxStore;
        impl ApiStoragePort for DummyCtxStore {
            fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }
        }

        let sample_ctx = r#"{"version":1,"items":[{"id":"ctx_secret","type":"response_preference","text":"secret","source":"manual","status":"active"}],"inactive_items":[]}"#;
        assert!(valid_doc(&serde_json::from_str::<Value>(sample_ctx).unwrap()).is_some());
        let sample_md = "## Preferences\n- Secret legacy pref\n";
        let sample_changes = r#"{"version":1,"changes":[{"id":"chg_secret","operation":"create","item_id":"ctx_secret","before":null,"after":{"id":"ctx_secret"},"created_at":"2026-01-01T00:00:00Z","undone_at":""}]}"#;
        let sample_pending = r#"[{"id":"pend_1","text":"secret"}]"#;
        let pad_over = |payload: &str| {
            let pad = (crate::MAX_NATIVE_JSON_BODY_BYTES + 1).saturating_sub(payload.len());
            format!("{}{payload}", " ".repeat(pad))
        };
        let make_sparse = |path: &Path| {
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            let f = std::fs::File::create(path).unwrap();
            f.set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
                .unwrap();
        };
        let item_count = |doc: &Map<String, Value>| {
            doc.get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        };

        let outside = tempfile::tempdir().unwrap();
        let outside_ctx = outside.path().join("ctx.json");
        let outside_md = outside.path().join("profile.md");
        let outside_chg = outside.path().join("changes.json");
        let outside_pend = outside.path().join("pending.json");
        std::fs::write(&outside_ctx, sample_ctx).unwrap();
        std::fs::write(&outside_md, sample_md).unwrap();
        std::fs::write(&outside_chg, sample_changes).unwrap();
        std::fs::write(&outside_pend, sample_pending).unwrap();

        #[cfg(unix)]
        {
            // 1. Symlinked context file is ignored (and does not migrate legacy profile).
            let d1 = tempfile::tempdir().unwrap();
            let cpath = context_path(d1.path(), "1");
            std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_ctx, &cpath).unwrap();
            assert_eq!(item_count(&load_context_doc(d1.path(), 1)), 0);

            // 2. Symlinked legacy profile is not migrated.
            let d2 = tempfile::tempdir().unwrap();
            let ppath = profile_path(d2.path(), "2");
            std::fs::create_dir_all(ppath.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_md, &ppath).unwrap();
            assert_eq!(item_count(&load_context_doc(d2.path(), 2)), 0);
            assert!(!context_path(d2.path(), "2").exists());

            // 3. Symlinked root context is not inherited by owner 1.
            let d3 = tempfile::tempdir().unwrap();
            let rpath = context_path(d3.path(), "");
            std::fs::create_dir_all(rpath.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_ctx, &rpath).unwrap();
            assert_eq!(item_count(&load_context_doc(d3.path(), 1)), 0);
            assert!(!context_path(d3.path(), "1").exists());

            // 4. Symlinked changes log is neither read on append nor undo.
            let d4 = tempfile::tempdir().unwrap();
            let chg_path = context_changes_path(d4.path(), "1");
            std::fs::create_dir_all(chg_path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_chg, &chg_path).unwrap();
            let routes = NativeRoutes::with_store(Arc::new(DummyCtxStore)).with_data_dir(d4.path());
            let principal = crate::auth::local_admin_context();
            let resp = handle_undo_context_change(
                &routes,
                &Method::POST,
                "/api/v4/context/changes/chg_secret/undo",
                "chg_secret",
                Some(&principal),
                "uc-undo-link",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let _ = append_context_change(d4.path(), "1", "create", None, Some(&json!({"id":"x"})));
            assert!(
                std::fs::symlink_metadata(&chg_path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "append_context_change must not replace or read symlinked changes log"
            );

            // 5. Symlinked pending profile returns empty.
            let d5 = tempfile::tempdir().unwrap();
            let pend_path = pending_path(d5.path(), "1");
            std::fs::create_dir_all(pend_path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside_pend, &pend_path).unwrap();
            assert!(load_pending_public(d5.path(), "1").is_empty());
        }

        // Oversized valid files and sparse files are rejected across all 6 read sites.
        let big_ctx_dir = tempfile::tempdir().unwrap();
        let cpath = context_path(big_ctx_dir.path(), "1");
        std::fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        std::fs::write(&cpath, pad_over(sample_ctx)).unwrap();
        assert_eq!(item_count(&load_context_doc(big_ctx_dir.path(), 1)), 0);
        make_sparse(&cpath);
        assert_eq!(item_count(&load_context_doc(big_ctx_dir.path(), 1)), 0);

        let big_md_dir = tempfile::tempdir().unwrap();
        let ppath = profile_path(big_md_dir.path(), "2");
        std::fs::create_dir_all(ppath.parent().unwrap()).unwrap();
        std::fs::write(
            &ppath,
            format!(
                "{sample_md}{}\n",
                " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1)
            ),
        )
        .unwrap();
        assert_eq!(item_count(&load_context_doc(big_md_dir.path(), 2)), 0);

        let big_root_dir = tempfile::tempdir().unwrap();
        let rpath = context_path(big_root_dir.path(), "");
        std::fs::create_dir_all(rpath.parent().unwrap()).unwrap();
        std::fs::write(&rpath, pad_over(sample_ctx)).unwrap();
        assert_eq!(item_count(&load_context_doc(big_root_dir.path(), 1)), 0);

        let big_chg_dir = tempfile::tempdir().unwrap();
        let chg_path = context_changes_path(big_chg_dir.path(), "1");
        std::fs::create_dir_all(chg_path.parent().unwrap()).unwrap();
        std::fs::write(&chg_path, pad_over(sample_changes)).unwrap();
        let routes =
            NativeRoutes::with_store(Arc::new(DummyCtxStore)).with_data_dir(big_chg_dir.path());
        let principal = crate::auth::local_admin_context();
        let resp = handle_undo_context_change(
            &routes,
            &Method::POST,
            "/api/v4/context/changes/chg_secret/undo",
            "chg_secret",
            Some(&principal),
            "uc-undo-big",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let big_pend_dir = tempfile::tempdir().unwrap();
        let pend_path = pending_path(big_pend_dir.path(), "1");
        std::fs::create_dir_all(pend_path.parent().unwrap()).unwrap();
        std::fs::write(&pend_path, pad_over(sample_pending)).unwrap();
        assert!(load_pending_public(big_pend_dir.path(), "1").is_empty());
        make_sparse(&pend_path);
        assert!(load_pending_public(big_pend_dir.path(), "1").is_empty());

        // Valid regular context & pending files still load normally.
        let ok_dir = tempfile::tempdir().unwrap();
        let ok_ctx = context_path(ok_dir.path(), "3");
        std::fs::create_dir_all(ok_ctx.parent().unwrap()).unwrap();
        std::fs::write(&ok_ctx, sample_ctx).unwrap();
        assert_eq!(item_count(&load_context_doc(ok_dir.path(), 3)), 1);
        let ok_pend = pending_path(ok_dir.path(), "3");
        std::fs::write(&ok_pend, sample_pending).unwrap();
        assert_eq!(load_pending_public(ok_dir.path(), "3").len(), 1);
    }
}
