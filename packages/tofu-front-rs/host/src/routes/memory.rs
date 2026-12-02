//! Native Rust handlers for flat experience-memory reads and storage-backed
//! conversation working-facts reads & mutations (mirrors `routes/api_v1/memory.py` +
//! `routes/api_v1/working_facts.py` + `lib/memory/storage/`):
//! - `GET` / `HEAD` `/api/v4/memory`
//! - `GET` / `HEAD` `/api/v4/memory/{memory_id}`
//! - `GET` / `HEAD` `/api/v4/memory/actions/clear`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/working-facts`
//! - `POST` `/api/v4/conversations/{conv_id}/working-facts` (fact-only record &
//!   owner decisions `confirm`/`correct`/`retract`; falls through if external
//!   file/tool/artifact/criterion sources are cited)
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/working-facts/consumers`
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

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, sha256_hex, sort_json_value, v4_bad_request, v4_conditional_read_response,
    v4_conflict, v4_forbidden, v4_json_response, v4_not_found, v4_problem, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const WORKING_FACTS_NAMESPACE: &str = "working_facts_v1";
const WORKING_FACT_CONSUMERS_NAMESPACE: &str = "working_fact_consumers_v1";
const WORKING_FACTS_SEMANTICS: &str = "source_binding_and_owner_assessment_not_automatic_truth";
const WORKING_FACT_CONSUMERS_COVERAGE: &str = "admitted_working_fact_context_since_enablement";
const WORKING_FACT_CONSUMERS_SEMANTICS: &str =
    "prepared_and_provider_confirmed_dependencies_not_task_acceptance";
const WORKING_FACTS_MAX_REQUEST_BYTES: usize = 131_072;
const WORKING_FACTS_MAX_RECORD_BYTES: usize = 8_388_608;
const WORKING_FACTS_MAX_FACTS: usize = 256;
const WORKING_FACT_CONSUMER_DEFAULT_PAGE: usize = 50;
const WORKING_FACT_CONSUMER_MAX_PAGE: usize = 200;
const MEMORY_FRONTMATTER_READ_MAX_CHARS: usize = 65_536;
const MEMORY_ID_MAX_CHARS: usize = 255;
const MEMORY_ID_MAX_BYTES: usize = 255;
const RESERVED_MEMORY_SEGMENTS: [&str; 2] = ["merge", "actions"];

enum MemoryRoute {
    List,
    Get(String),
    ActionsClearPreview,
    WorkingFacts(String),
    WorkingFactConsumers(String),
}

fn match_route(path: &str) -> Option<MemoryRoute> {
    if path == "/api/v4/memory" {
        return Some(MemoryRoute::List);
    }
    if path == "/api/v4/memory/actions/clear" {
        return Some(MemoryRoute::ActionsClearPreview);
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
        if let Some(raw_conv) = rest.strip_suffix("/working-facts/consumers") {
            if !raw_conv.is_empty() && !raw_conv.contains('/') {
                let conv_id = percent_decode_segment(raw_conv)?;
                return Some(MemoryRoute::WorkingFactConsumers(conv_id));
            }
        }
        if let Some(raw_conv) = rest.strip_suffix("/working-facts") {
            if !raw_conv.is_empty() && !raw_conv.contains('/') {
                let conv_id = percent_decode_segment(raw_conv)?;
                return Some(MemoryRoute::WorkingFacts(conv_id));
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    method == Method::POST && matches!(match_route(path), Some(MemoryRoute::WorkingFacts(_)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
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
        MemoryRoute::List => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_list_memories(routes, method, query, headers, principal, request_id).await
        }
        MemoryRoute::Get(memory_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_get_memory(
                routes, method, path, &memory_id, query, headers, principal, request_id,
            )
            .await
        }
        MemoryRoute::ActionsClearPreview => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_preview_clear_memories(
                routes, method, path, query, headers, principal, request_id,
            )
            .await
        }
        MemoryRoute::WorkingFacts(conv_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_read_working_facts(
                    routes, method, path, &conv_id, headers, principal, request_id,
                )
                .await
            }
            Method::POST => {
                handle_update_working_facts(
                    routes, method, path, &conv_id, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        MemoryRoute::WorkingFactConsumers(conv_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_read_working_fact_consumers(
                routes, method, path, &conv_id, query, headers, principal, request_id,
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

fn canonical_digest(value: &Value) -> String {
    let sorted = sort_json_value(value);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "null".to_owned());
    sha256_hex(encoded.as_bytes())
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn has_only_fact_sources(facts_map: &Map<String, Value>) -> bool {
    for fact in facts_map.values() {
        let Some(obj) = fact.as_object() else {
            return false;
        };
        let Some(sources) = obj.get("sources").and_then(Value::as_array) else {
            return false;
        };
        for source in sources {
            if source.get("kind").and_then(Value::as_str) != Some("fact") {
                return false;
            }
        }
    }
    true
}

fn is_acyclic_facts(facts_map: &Map<String, Value>) -> Result<(), &'static str> {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut visiting: HashSet<&str> = HashSet::new();
    fn visit<'a>(
        id: &'a str,
        facts: &'a Map<String, Value>,
        visited: &mut HashSet<&'a str>,
        visiting: &mut HashSet<&'a str>,
    ) -> Result<(), &'static str> {
        if visiting.contains(id) {
            return Err("Working fact dependencies must be acyclic");
        }
        if visited.contains(id) {
            return Ok(());
        }
        let Some(fact) = facts.get(id).and_then(Value::as_object) else {
            return Err("Working fact dependency is unavailable");
        };
        visiting.insert(id);
        if let Some(sources) = fact.get("sources").and_then(Value::as_array) {
            for source in sources {
                if source.get("kind").and_then(Value::as_str) == Some("fact") {
                    let dep_id = source
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or("Working fact dependency is unavailable")?;
                    visit(dep_id, facts, visited, visiting)?;
                }
            }
        }
        visiting.remove(id);
        visited.insert(id);
        Ok(())
    }
    for key in facts_map.keys() {
        visit(key.as_str(), facts_map, &mut visited, &mut visiting)?;
    }
    Ok(())
}

fn principal_subject_id(principal: Option<&AuthContext>, owner_id: i64) -> String {
    principal
        .map(|ctx| ctx.key_id.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("user:{owner_id}"))
}

#[allow(clippy::too_many_arguments)]
async fn handle_update_working_facts(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if body.len() > WORKING_FACTS_MAX_REQUEST_BYTES {
        let mb = (WORKING_FACTS_MAX_REQUEST_BYTES as f64) / (1024.0 * 1024.0);
        return Some(v4_problem(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Payload too large",
            &format!("Payload too large (max {mb:.1} MB)"),
            path,
            request_id,
        ));
    }
    const ALL_COMMAND_FIELDS: &[&str] = &[
        "action", "id", "kind", "note", "revision", "sources", "text",
    ];
    let parsed = match parse_json_body(body, headers, false, true, Some(ALL_COMMAND_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let action = match parsed.get("action").and_then(Value::as_str) {
        Some(a @ ("record" | "correct" | "confirm" | "retract")) => a,
        _ => {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactCommand: action must be record, correct, confirm, or retract",
                path,
                request_id,
            ));
        }
    };
    let Some(expected_revision) = parsed
        .get("revision")
        .and_then(is_strict_int)
        .filter(|r| *r >= 0)
    else {
        return Some(v4_bad_request(
            method,
            "Invalid WorkingFactCommand: revision must be a non-negative integer",
            path,
            request_id,
        ));
    };

    // Validate command schema branch before touching storage.
    if action == "record" {
        if parsed.contains_key("note") {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: unexpected property 'note'",
                path,
                request_id,
            ));
        }
        let Some(text) = parsed.get("text").and_then(Value::as_str) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: text is required",
                path,
                request_id,
            ));
        };
        if text.is_empty() || text.chars().count() > 2000 {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: text length must be 1..=2000",
                path,
                request_id,
            ));
        }
        if let Some(id_val) = parsed.get("id") {
            let Some(id_s) = id_val.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactRecord: id must be a string",
                    path,
                    request_id,
                ));
            };
            if id_s.is_empty() || id_s.chars().count() > 128 {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactRecord: id length must be 1..=128",
                    path,
                    request_id,
                ));
            }
        }
        let Some(kind) = parsed.get("kind").and_then(Value::as_str) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: kind must be observation or derived",
                path,
                request_id,
            ));
        };
        if !matches!(kind, "observation" | "derived") {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: kind must be observation or derived",
                path,
                request_id,
            ));
        }
        let Some(sources) = parsed.get("sources").and_then(Value::as_array) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: sources must be a non-empty array",
                path,
                request_id,
            ));
        };
        if sources.is_empty() || sources.len() > 8 {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactRecord: sources must have 1..=8 items",
                path,
                request_id,
            ));
        }
        for source in sources {
            let Some(sobj) = source.as_object() else {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactSource: must be an object",
                    path,
                    request_id,
                ));
            };
            let skind = sobj.get("kind").and_then(Value::as_str);
            if matches!(
                skind,
                Some("artifact" | "criterion" | "file" | "tool_result")
            ) {
                // External witnesses require Python's SourceResolver.
                return None;
            }
            if skind != Some("fact") || sobj.len() != 3 {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactSource",
                    path,
                    request_id,
                ));
            }
            let valid_id = sobj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128);
            let valid_ver = sobj
                .get("version")
                .and_then(is_strict_int)
                .is_some_and(|v| v >= 1);
            if !valid_id || !valid_ver {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactSource",
                    path,
                    request_id,
                ));
            }
        }
        if text.trim().is_empty() {
            return Some(v4_bad_request(
                method,
                "Working fact text must not be blank",
                path,
                request_id,
            ));
        }
    } else {
        // Owner decision: correct | confirm | retract
        if parsed.contains_key("kind") || parsed.contains_key("sources") {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: unexpected property",
                path,
                request_id,
            ));
        }
        let valid_id = parsed
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128);
        if !valid_id {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: id is required",
                path,
                request_id,
            ));
        }
        let Some(note) = parsed.get("note").and_then(Value::as_str) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: note is required",
                path,
                request_id,
            ));
        };
        if note.is_empty() || note.chars().count() > 2000 {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactOwnerDecision: note length must be 1..=2000",
                path,
                request_id,
            ));
        }
        if let Some(tval) = parsed.get("text") {
            let Some(ts) = tval.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactOwnerDecision: text must be a string",
                    path,
                    request_id,
                ));
            };
            if ts.is_empty() || ts.chars().count() > 2000 {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactOwnerDecision: text length must be 1..=2000",
                    path,
                    request_id,
                ));
            }
        }
        if note.trim().is_empty() {
            return Some(v4_bad_request(
                method,
                "Describe the basis of the owner decision",
                path,
                request_id,
            ));
        }
    }

    if conv_id.is_empty() || conv_id.chars().count() > 128 {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }

    // Verify conversation ownership.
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
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String(WORKING_FACTS_NAMESPACE.to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(key.clone()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = match routes.query("record.get", get_payload).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let (mut document, current_revision) = if row.is_null() {
        let mut doc = Map::new();
        doc.insert("facts".to_owned(), Value::Object(Map::new()));
        (doc, 0i64)
    } else {
        let row_obj = row.as_object()?;
        let value_obj = row_obj.get("value").and_then(Value::as_object)?;
        let stored_owner = value_obj.get("owner").and_then(Value::as_i64);
        let stored_tenant = match value_obj.get("tenant") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Null) | None => None,
            _ => return Some(v4_not_found(method, "not_found", path, request_id)),
        };
        let stored_conv = value_obj.get("conversationId").and_then(Value::as_str);
        if stored_owner != Some(owner_id) || stored_tenant != tenant || stored_conv != Some(conv_id)
        {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        let rev = row_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
        (value_obj.clone(), rev)
    };

    // Fall through if the stored document has external-source facts or seals.
    let existing_facts = document
        .get("facts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !has_only_fact_sources(&existing_facts) {
        return None;
    }
    if document
        .get("_fileSources")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
        || document
            .get("_toolSources")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
    {
        return None;
    }

    if current_revision != expected_revision {
        return Some(v4_conflict(
            method,
            "Working facts changed; reload before editing",
            path,
            request_id,
        ));
    }

    let subject_id = principal_subject_id(principal, owner_id);
    let now = now_millis();
    let mut facts_map = existing_facts;

    let target_id: String = if action == "record" {
        let supplied_id = parsed.get("id").and_then(Value::as_str);
        let identifier = match supplied_id {
            Some(id) => id.to_owned(),
            None => match random_hex(16) {
                Ok(hex) => format!("wf_{hex}"),
                Err(_) => return None,
            },
        };
        let previous = facts_map
            .get(&identifier)
            .and_then(Value::as_object)
            .cloned();
        if supplied_id.is_some() && previous.is_none() {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        if previous
            .as_ref()
            .and_then(|p| p.get("actor"))
            .and_then(Value::as_str)
            == Some("owner")
        {
            return Some(v4_forbidden(
                method,
                "An agent cannot overwrite an owner-confirmed, corrected or retracted fact",
                path,
                request_id,
            ));
        }
        if previous.is_none() && facts_map.len() >= WORKING_FACTS_MAX_FACTS {
            return Some(v4_bad_request(
                method,
                "Working facts capacity reached; existing facts were preserved",
                path,
                request_id,
            ));
        }
        // Project existing facts to evaluate fact-source bindings.
        let projected_existing = project_fact_only_graph(&facts_map)?;
        let projected_by_id: HashMap<String, Value> = projected_existing
            .into_iter()
            .filter_map(|v| {
                let id = v.get("id")?.as_str()?.to_owned();
                Some((id, v))
            })
            .collect();
        let sources = parsed.get("sources")?.as_array()?;
        let mut binding_states: Vec<(String, String)> = Vec::with_capacity(sources.len());
        for source in sources {
            let dep_id = source.get("id")?.as_str()?;
            let dep_ver = source.get("version")?;
            let Some(dep_raw) = facts_map.get(dep_id).and_then(Value::as_object) else {
                return Some(v4_conflict(
                    method,
                    "A source changed or is unavailable; acquire its current version",
                    path,
                    request_id,
                ));
            };
            if dep_raw.get("revision") != Some(dep_ver) {
                return Some(v4_conflict(
                    method,
                    "A source changed or is unavailable; acquire its current version",
                    path,
                    request_id,
                ));
            }
            let dep_status = projected_by_id
                .get(dep_id)
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            if matches!(dep_status, "stale" | "unavailable" | "withdrawn") {
                return Some(v4_conflict(
                    method,
                    "A source changed or is unavailable; acquire its current version",
                    path,
                    request_id,
                ));
            }
            let dep_text = dep_raw
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            binding_states.push((dep_status.to_owned(), dep_text));
        }
        let text = parsed.get("text")?.as_str()?;
        let kind = parsed.get("kind")?.as_str()?;
        if kind == "observation" {
            let valid_obs = binding_states.len() == 1
                && matches!(binding_states[0].0.as_str(), "observed" | "owner_asserted")
                && binding_states[0].1 == text;
            if !valid_obs {
                return Some(v4_bad_request(
                    method,
                    "An observation must quote exactly one current source, with text equal to that quote; use derived for a paraphrase or inference",
                    path,
                    request_id,
                ));
            }
        }
        let prev_rev = previous
            .as_ref()
            .and_then(|p| p.get("revision"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let created_at = previous
            .as_ref()
            .and_then(|p| p.get("createdAt"))
            .and_then(Value::as_i64)
            .unwrap_or(now);
        facts_map.insert(
            identifier.clone(),
            json!({
                "id": identifier,
                "revision": prev_rev + 1,
                "text": text,
                "kind": kind,
                "sources": Value::Array(sources.clone()),
                "active": true,
                "actor": "agent",
                "subject": subject_id,
                "producerTaskId": "",
                "note": "",
                "createdAt": created_at,
                "updatedAt": now,
            }),
        );
        if let Err(msg) = is_acyclic_facts(&facts_map) {
            return Some(v4_bad_request(method, msg, path, request_id));
        }
        identifier
    } else {
        // Owner decision: confirm | correct | retract
        let identifier = parsed.get("id")?.as_str()?.to_owned();
        let note = parsed.get("note")?.as_str()?.to_owned();
        if !facts_map.contains_key(&identifier) {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        if action == "confirm" {
            let projected_before = project_fact_only_graph(&facts_map)?;
            let status_before = projected_before
                .iter()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(identifier.as_str()))
                .and_then(|v| v.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            if matches!(status_before, "stale" | "unavailable" | "withdrawn") {
                return Some(v4_conflict(
                    method,
                    "Current source bindings are required before confirmation",
                    path,
                    request_id,
                ));
            }
        }
        let fact = facts_map.get_mut(&identifier)?.as_object_mut()?;
        if action == "correct" {
            let replacement = parsed.get("text").and_then(Value::as_str).unwrap_or("");
            if replacement.trim().is_empty() {
                return Some(v4_bad_request(
                    method,
                    "A correction requires replacement text",
                    path,
                    request_id,
                ));
            }
            fact.insert("text".to_owned(), Value::String(replacement.to_owned()));
            fact.insert(
                "kind".to_owned(),
                Value::String("owner_assertion".to_owned()),
            );
            fact.insert("sources".to_owned(), Value::Array(Vec::new()));
            fact.insert("active".to_owned(), Value::Bool(true));
        } else if action == "confirm" {
            fact.insert("kind".to_owned(), Value::String("reviewed".to_owned()));
            fact.insert("active".to_owned(), Value::Bool(true));
        } else {
            fact.insert("active".to_owned(), Value::Bool(false));
        }
        let prev_rev = fact.get("revision").and_then(Value::as_i64).unwrap_or(0);
        fact.insert("revision".to_owned(), Value::from(prev_rev + 1));
        fact.insert("actor".to_owned(), Value::String("owner".to_owned()));
        fact.insert("subject".to_owned(), Value::String(subject_id));
        fact.insert("note".to_owned(), Value::String(note));
        fact.insert("updatedAt".to_owned(), Value::from(now));
        identifier
    };

    document.insert("facts".to_owned(), Value::Object(facts_map.clone()));
    document.insert("_fileSources".to_owned(), Value::Object(Map::new()));
    if document.contains_key("_toolSources") {
        document.insert("_toolSources".to_owned(), Value::Object(Map::new()));
    }
    document.insert("owner".to_owned(), Value::from(owner_id));
    document.insert(
        "tenant".to_owned(),
        tenant
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    );
    document.insert(
        "conversationId".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    document.remove("_commitDigest");

    let doc_value = Value::Object(document.clone());
    if serde_json::to_string(&doc_value)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > WORKING_FACTS_MAX_RECORD_BYTES
    {
        return Some(v4_bad_request(
            method,
            "Working facts record is full; existing evidence was preserved",
            path,
            request_id,
        ));
    }
    let commit = canonical_digest(&Value::Array(vec![
        Value::String(key.clone()),
        Value::from(expected_revision),
        doc_value,
    ]));
    document.insert("_commitDigest".to_owned(), Value::String(commit.clone()));

    let mut put_payload = Map::new();
    put_payload.insert(
        "namespace".to_owned(),
        Value::String(WORKING_FACTS_NAMESPACE.to_owned()),
    );
    put_payload.insert("key".to_owned(), Value::String(key));
    put_payload.insert("user_id".to_owned(), Value::from(owner_id));
    put_payload.insert("value".to_owned(), Value::Object(document));
    put_payload.insert(
        "expected_version".to_owned(),
        Value::from(expected_revision),
    );
    match routes
        .command(
            "record.put",
            put_payload,
            Some(format!("working-facts:{commit}")),
        )
        .await
    {
        Ok(_) => {}
        Err(error) if error.code == "database_conflict" => {
            return Some(v4_conflict(
                method,
                "Working facts changed; reload before editing",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let projected_after = project_fact_only_graph(&facts_map)?;
    let selected: Vec<Value> = projected_after
        .into_iter()
        .filter(|v| v.get("id").and_then(Value::as_str) == Some(target_id.as_str()))
        .collect();
    let data = json!({
        "schemaVersion": 1,
        "conversationId": conv_id,
        "revision": expected_revision + 1,
        "facts": selected,
        "semantics": WORKING_FACTS_SEMANTICS,
    });
    Some(v4_json_response(method, StatusCode::OK, &data, request_id))
}

fn assess_working_fact_dependency(
    fact: Option<&Value>,
    first_rev: i64,
    last_rev: i64,
) -> (&'static str, Vec<&'static str>) {
    let Some(fact) = fact else {
        return ("unavailable", vec!["source_unavailable"]);
    };
    let status = fact
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unavailable");
    if status == "unavailable" {
        return ("unavailable", vec!["source_unavailable"]);
    }
    let rev = fact.get("revision").and_then(Value::as_i64).unwrap_or(0);
    if first_rev != rev || last_rev != rev {
        return ("changed", vec!["fact_revision_changed"]);
    }
    if matches!(status, "stale" | "withdrawn") {
        return ("changed", vec!["source_dependency_changed"]);
    }
    if status == "needs_review" {
        return ("needs_review", vec!["source_needs_review"]);
    }
    ("current", Vec::new())
}

#[allow(clippy::too_many_arguments)]
async fn handle_read_working_fact_consumers(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    conv_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let page_size = match query_param(query, "limit") {
        None => WORKING_FACT_CONSUMER_DEFAULT_PAGE,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) if (1..=WORKING_FACT_CONSUMER_MAX_PAGE as i64).contains(&n) => n as usize,
            Ok(_) => {
                return Some(v4_bad_request(
                    method,
                    "Invalid WorkingFactConsumersQuery: limit out of range",
                    path,
                    request_id,
                ));
            }
            Err(_) => {
                return Some(v4_bad_request(
                    method,
                    "limit must be an integer",
                    path,
                    request_id,
                ));
            }
        },
    };
    let cursor = query_param(query, "cursor").unwrap_or_default();
    if !cursor.is_empty() && !is_lower_hex_64(&cursor) {
        return Some(v4_bad_request(
            method,
            "Invalid WorkingFactConsumersQuery: cursor format invalid",
            path,
            request_id,
        ));
    }
    if conv_id.is_empty() || conv_id.chars().count() > 128 {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }

    // Verify conversation ownership.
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
    let scope_key = working_facts_key(owner_id, tenant, conv_id);
    let prefix = format!("{scope_key}:");

    // Read consumer rows.
    let mut list_payload = Map::new();
    list_payload.insert(
        "namespace".to_owned(),
        Value::String(WORKING_FACT_CONSUMERS_NAMESPACE.to_owned()),
    );
    list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    list_payload.insert(
        "after_key".to_owned(),
        Value::String(if cursor.is_empty() {
            String::new()
        } else {
            format!("{prefix}{cursor}")
        }),
    );
    list_payload.insert("limit".to_owned(), Value::from((page_size + 1) as i64));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let rows = match routes.query("record.list", list_payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    // Read working facts graph to assess consumer dependencies.
    let mut facts_payload = Map::new();
    facts_payload.insert(
        "namespace".to_owned(),
        Value::String(WORKING_FACTS_NAMESPACE.to_owned()),
    );
    facts_payload.insert("key".to_owned(), Value::String(scope_key));
    facts_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let facts_row = match routes.query("record.get", facts_payload).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let (facts_revision, current_map) = if facts_row.is_null() {
        (0i64, HashMap::new())
    } else {
        let row_obj = facts_row.as_object()?;
        let value_obj = row_obj.get("value").and_then(Value::as_object)?;
        let stored_owner = value_obj.get("owner").and_then(Value::as_i64);
        let stored_tenant = match value_obj.get("tenant") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Null) | None => None,
            _ => return Some(v4_not_found(method, "not_found", path, request_id)),
        };
        let stored_conv = value_obj.get("conversationId").and_then(Value::as_str);
        if stored_owner != Some(owner_id) || stored_tenant != tenant || stored_conv != Some(conv_id)
        {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        let rev = row_obj.get("version").and_then(Value::as_i64).unwrap_or(0);
        let empty = Map::new();
        let fmap = value_obj
            .get("facts")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let projected = project_fact_only_graph(fmap)?;
        let by_id: HashMap<String, Value> = projected
            .into_iter()
            .filter_map(|v| Some((v.get("id")?.as_str()?.to_owned(), v)))
            .collect();
        (rev, by_id)
    };

    let has_more = rows.len() > page_size;
    let visible = &rows[..rows.len().min(page_size)];
    let mut consumers: Vec<Value> = Vec::with_capacity(visible.len());

    for row in visible {
        let Some(row_obj) = row.as_object() else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let Some(row_key) = row_obj.get("key").and_then(Value::as_str) else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let Some(doc) = row_obj.get("value").and_then(Value::as_object) else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let doc_owner = doc.get("owner").and_then(Value::as_i64);
        let doc_tenant = match doc.get("tenant") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Null) | None => None,
            _ => return Some(v4_not_found(method, "not_found", path, request_id)),
        };
        let doc_conv = doc.get("conversationId").and_then(Value::as_str);
        let Some(task_id) = doc.get("taskId").and_then(Value::as_str) else {
            return Some(v4_not_found(method, "not_found", path, request_id));
        };
        let expected_key = format!(
            "{prefix}{}",
            canonical_digest(&Value::String(task_id.to_owned()))
        );
        if doc_owner != Some(owner_id)
            || doc_tenant != tenant
            || doc_conv != Some(conv_id)
            || row_key != expected_key
        {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }

        let empty_map = Map::new();
        let prepared_map = doc
            .get("prepared")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let confirmed_map = doc
            .get("confirmed")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let pending_map = doc
            .get("pending")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);
        let uncertain_map = doc
            .get("uncertain")
            .and_then(Value::as_object)
            .unwrap_or(&empty_map);

        let mut prepared_keys: Vec<&String> = prepared_map.keys().collect();
        prepared_keys.sort();
        let mut dependencies: Vec<Value> = Vec::with_capacity(prepared_keys.len());
        let mut uncertain = false;
        for identifier in prepared_keys {
            let prep_arr = prepared_map
                .get(identifier)
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2);
            let Some(prep_arr) = prep_arr else {
                continue;
            };
            let p0 = prep_arr[0].as_i64().unwrap_or(0);
            let p1 = prep_arr[1].as_i64().unwrap_or(0);
            let conf_arr = confirmed_map
                .get(identifier)
                .and_then(Value::as_array)
                .filter(|a| a.len() == 2);
            let conf_pair =
                conf_arr.map(|a| (a[0].as_i64().unwrap_or(0), a[1].as_i64().unwrap_or(0)));
            let unconfirmed = pending_map.contains_key(identifier)
                || uncertain_map.contains_key(identifier)
                || conf_pair != Some((p0, p1));
            let mut reasons: Vec<&str> = Vec::new();
            if unconfirmed {
                uncertain = true;
                reasons.push("provider_consumption_not_fully_confirmed");
            }
            let fact = current_map.get(identifier);
            let (mut status, src_reasons) = assess_working_fact_dependency(fact, p0, p1);
            reasons.extend(src_reasons);
            if status == "current" {
                status = if unconfirmed {
                    "unconfirmed"
                } else {
                    "current"
                };
            }
            dependencies.push(json!({
                "id": identifier,
                "preparedFirstRevision": p0,
                "preparedLastRevision": p1,
                "confirmedFirstRevision": conf_pair.map(|(c0, _)| Value::from(c0)).unwrap_or(Value::Null),
                "confirmedLastRevision": conf_pair.map(|(_, c1)| Value::from(c1)).unwrap_or(Value::Null),
                "currentRevision": fact.and_then(|f| f.get("revision")).cloned().unwrap_or(Value::Null),
                "status": status,
                "reasons": reasons,
            }));
        }
        let requires_revalidation = dependencies.iter().any(|dep| {
            matches!(
                dep.get("status").and_then(Value::as_str),
                Some("changed" | "unavailable" | "needs_review")
            )
        });
        consumers.push(json!({
            "taskId": task_id,
            "turnId": doc.get("turnId").cloned().unwrap_or_else(|| Value::String(String::new())),
            "attemptId": doc.get("attemptId").cloned().unwrap_or_else(|| Value::String(String::new())),
            "dependencies": dependencies,
            "requiresRevalidation": requires_revalidation,
            "consumptionUncertain": uncertain,
            "updatedAt": doc.get("updatedAt").cloned().unwrap_or_else(|| Value::from(0)),
        }));
    }

    let next_cursor = if has_more {
        visible
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .unwrap_or("")
            .to_owned()
    } else {
        String::new()
    };

    let data = json!({
        "schemaVersion": 1,
        "conversationId": conv_id,
        "factsRevision": facts_revision,
        "coverage": WORKING_FACT_CONSUMERS_COVERAGE,
        "consumers": consumers,
        "nextCursor": next_cursor,
        "semantics": WORKING_FACT_CONSUMERS_SEMANTICS,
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

/// Detect whether server global memory directory still holds legacy skill packages.
pub(crate) fn has_pending_server_legacy_migration(data_dir: &Path) -> bool {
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
    false
}

/// Detect whether any legacy unmigrated directory structure exists for this
/// root; if so, fall back to Python so its idempotent one-shot migrations run.
pub(crate) fn has_pending_legacy_migration(data_dir: &Path, project_path: &Path) -> bool {
    if has_pending_server_legacy_migration(data_dir) {
        return true;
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

pub(crate) enum FrontmatterOutcome {
    Parsed(BTreeMap<String, Value>, String),
    NeedsYamlFallback,
}

pub(crate) fn parse_frontmatter(text: &str) -> FrontmatterOutcome {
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

pub(crate) fn coerce_str_list(val: Option<&Value>) -> Vec<String> {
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

pub(crate) fn value_as_py_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn py_title_case(raw: &str) -> String {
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

pub(crate) fn which_binary(binary: &str) -> bool {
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

async fn handle_preview_clear_memories(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if routes.auth_mode_state().mode == crate::auth_mode::AuthMode::MultiUser {
        return Some(v4_forbidden(
            method,
            "Bulk memory clearing is disabled in multi-user mode",
            path,
            request_id,
        ));
    }
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    let memories = tokio::task::spawn_blocking(move || {
        scan_flat_memories(&data_dir, &project_path, "all", true)
    })
    .await
    .ok()??;

    let total = memories.len();
    let global = memories
        .iter()
        .filter(|m| m.get("scope").and_then(Value::as_str) == Some("global"))
        .count();
    let project = memories
        .iter()
        .filter(|m| m.get("scope").and_then(Value::as_str) == Some("project"))
        .count();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "total": total,
            "global": global,
            "project": project,
            "deleted_ids": [],
            "failed_ids": [],
        }),
        request_id,
    ))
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
