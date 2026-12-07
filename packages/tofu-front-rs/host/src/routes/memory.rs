//! Native Rust handlers for flat experience-memory CRUD and storage-backed
//! conversation working-facts reads & mutations (mirrors `routes/api_v1/memory.py` +
//! `routes/api_v1/working_facts.py` + `lib/memory/storage/`):
//! - `GET` / `HEAD` / `POST` `/api/v4/memory`
//! - `GET` / `HEAD` / `PUT` / `DELETE` `/api/v4/memory/{memory_id}`
//! - `POST` `/api/v4/memory/{memory_id}/toggle` (flat memories and visible installed skill packages)
//! - `POST` `/api/v4/memory/merge`
//! - `GET` / `HEAD` / `POST` `/api/v4/memory/actions/clear`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/working-facts`
//! - `POST` `/api/v4/conversations/{conv_id}/working-facts` (fact, artifact and
//!   criterion sources, plus owner decisions `confirm`/`correct`/`retract`)
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/working-facts/consumers`
//!
//! Intentionally kept proxied to Python:
//! - Legacy unmigrated memory stores (present `.tofu/skills/global`, flat
//!   `.tofu/skills/*.md`, or package dirs inside `memories/global`).

use crate::auth::AuthContext;
use crate::routes::skills::{self, SkillToggleError};
use crate::routes::{
    civil_from_unix_secs, is_strict_int, now_millis, parse_json_body, percent_decode_segment,
    query_param, random_hex, require_owner_id, sha256_hex, sort_json_value, v4_bad_request,
    v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[path = "memory/working_fact_seals.rs"]
mod working_fact_seals;
#[path = "memory/working_fact_sources.rs"]
mod working_fact_sources;
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use working_fact_sources::QuotedSources;

use tofu_contracts::working_facts_records::{self, RecordError, ScopedRecord};
use tofu_memory::working_facts::commands::{ProposalAuthor, ProposalError, RecordProposal};
const WORKING_FACTS_SEMANTICS: &str = "source_binding_and_owner_assessment_not_automatic_truth";
const WORKING_FACT_CONSUMERS_COVERAGE: &str = "admitted_working_fact_context_since_enablement";
const WORKING_FACT_CONSUMERS_SEMANTICS: &str =
    "prepared_and_provider_confirmed_dependencies_not_task_acceptance";
const WORKING_FACTS_MAX_REQUEST_BYTES: usize = 131_072;
const WORKING_FACT_CONSUMER_DEFAULT_PAGE: usize = 50;
const WORKING_FACT_CONSUMER_MAX_PAGE: usize = 200;
const MEMORY_FRONTMATTER_READ_MAX_CHARS: usize = 65_536;
const MEMORY_NAME_MAX_CHARS: usize = 160;
const MEMORY_DESCRIPTION_MAX_CHARS: usize = 512;
const MEMORY_TRIGGER_MAX_CHARS: usize = 512;
const MEMORY_BODY_MAX_CHARS: usize = 32_768;
const MEMORY_TAG_MAX_ITEMS: usize = 32;
const MEMORY_TAG_MAX_CHARS: usize = 64;
const MEMORY_ID_MAX_CHARS: usize = 255;
const MEMORY_ID_MAX_BYTES: usize = 255;
const MEMORY_GENERATED_ID_MAX_BYTES: usize = 192;
const MEMORY_MERGE_MAX_ITEMS: usize = 32;
const MEMORY_POINTER_MAX_CHARS: usize = 512;
const MEMORY_STATUSES: [&str; 3] = ["active", "disproved", "superseded"];
pub(crate) const MEMORY_STATUS_REASONS: [&str; 6] = [
    "stale",
    "disproved",
    "duplicate",
    "conflicts_with_owner_decision",
    "owner_revoked",
    "needs_owner_confirmation",
];
const CONTENT_KEYS: [&str; 5] = ["name", "description", "trigger", "body", "tags"];
const UPDATABLE_KEYS: [&str; 12] = [
    "name",
    "description",
    "trigger",
    "body",
    "tags",
    "enabled",
    "requires_bins",
    "requires_env",
    "sensitive",
    "status",
    "status_reason",
    "superseded_by",
];
const RESERVED_MEMORY_SEGMENTS: [&str; 2] = ["merge", "actions"];

enum MemoryRoute {
    List,
    Item(String),
    Toggle(String),
    Merge,
    ActionsClear,
    WorkingFacts(String),
    WorkingFactConsumers(String),
}

fn match_route(path: &str) -> Option<MemoryRoute> {
    if path == "/api/v4/memory" {
        return Some(MemoryRoute::List);
    }
    if path == "/api/v4/memory/merge" {
        return Some(MemoryRoute::Merge);
    }
    if path == "/api/v4/memory/actions/clear" {
        return Some(MemoryRoute::ActionsClear);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/memory/") {
        if let Some(raw_id) = rest.strip_suffix("/toggle") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                let decoded = percent_decode_segment(raw_id)?;
                if !RESERVED_MEMORY_SEGMENTS.contains(&decoded.as_str()) {
                    return Some(MemoryRoute::Toggle(decoded));
                }
            }
            return None;
        }
        if !rest.is_empty() && !rest.contains('/') {
            let decoded = percent_decode_segment(rest)?;
            if !RESERVED_MEMORY_SEGMENTS.contains(&decoded.as_str()) {
                return Some(MemoryRoute::Item(decoded));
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
    matches!(
        (method, match_route(path)),
        (&Method::POST, Some(MemoryRoute::List))
            | (&Method::PUT, Some(MemoryRoute::Item(_)))
            | (&Method::DELETE, Some(MemoryRoute::Item(_)))
            | (&Method::POST, Some(MemoryRoute::Toggle(_)))
            | (&Method::POST, Some(MemoryRoute::Merge))
            | (&Method::POST, Some(MemoryRoute::ActionsClear))
            | (&Method::POST, Some(MemoryRoute::WorkingFacts(_)))
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        MemoryRoute::List => match *method {
            Method::GET | Method::HEAD => {
                handle_list_memories(routes, method, query, headers, principal, request_id).await
            }
            Method::POST => {
                handle_create_memory(
                    routes, method, path, query, headers, body, peer_ip, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        MemoryRoute::Item(memory_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_get_memory(
                    routes, method, path, &memory_id, query, headers, principal, request_id,
                )
                .await
            }
            Method::PUT => {
                handle_update_memory(
                    routes, method, path, &memory_id, query, headers, body, peer_ip, principal,
                    request_id,
                )
                .await
            }
            Method::DELETE => {
                handle_delete_memory(
                    routes, method, path, &memory_id, query, principal, request_id,
                )
                .await
            }
            _ => None,
        },
        MemoryRoute::Toggle(memory_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_toggle_memory(
                routes, method, path, &memory_id, query, headers, body, principal, request_id,
            )
            .await
        }
        MemoryRoute::Merge => {
            if *method != Method::POST {
                return None;
            }
            handle_merge_memories(
                routes, method, path, query, headers, body, peer_ip, principal, request_id,
            )
            .await
        }
        MemoryRoute::ActionsClear => match *method {
            Method::GET | Method::HEAD => {
                handle_preview_clear_memories(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await
            }
            Method::POST => {
                handle_clear_memories(
                    routes, method, path, query, headers, body, principal, request_id,
                )
                .await
            }
            _ => None,
        },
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
    working_facts_records::key(owner as u64, tenant, conv_id, sha256_hex)
}

fn project_fact_graph(facts: &Map<String, Value>, quoted: &QuotedSources) -> Option<Vec<Value>> {
    tofu_memory::working_facts::project_graph(facts, |source| quoted.state(source))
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
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Ok(_) => {}
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    let scope = ScopedRecord::new(owner_id as u64, tenant, conv_id, sha256_hex);
    let row = match routes.query("record.get", scope.request()).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let view = match scope.view(&row) {
        Ok(view) => view,
        Err(error) => return Some(working_fact_record_problem(method, error, path, request_id)),
    };
    let empty_document = Map::new();
    let (value_obj, revision) = view.map_or((&empty_document, 0), |view| (view.document, view.revision));
    let empty = Map::new();
    let facts_map = value_obj
        .get("facts")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let quoted = match QuotedSources::load(routes, owner_id, tenant, conv_id, value_obj, &[]).await {
        Ok(sources) => sources,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let projected_facts = project_fact_graph(facts_map, &quoted)?;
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

fn working_fact_record_problem(
    method: &Method,
    error: RecordError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    match error {
        RecordError::ScopeMismatch => v4_not_found(method, "not_found", path, request_id),
        RecordError::InvalidRecord => v4_internal_error(method, "Working facts record is invalid", path, request_id),
        RecordError::Full => v4_bad_request(method, "Working facts record is full; existing evidence was preserved", path, request_id),
        RecordError::RevisionExhausted => v4_bad_request(method, "Working facts revision is exhausted", path, request_id),
    }
}

fn canonical_digest(value: &Value) -> String {
    let sorted = sort_json_value(value);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "null".to_owned());
    sha256_hex(encoded.as_bytes())
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
    let proposal = if action == "record" {
        match RecordProposal::parse(&parsed) {
            Ok(proposal) => Some(proposal),
            Err(message) => return Some(v4_bad_request(method, message, path, request_id)),
        }
    } else {
        None
    };
    let (expected_revision, committed_revision) = if let Some(proposal) = &proposal {
        (proposal.revision, proposal.next_revision)
    } else {
        let Some(revision) = parsed.get("revision").and_then(is_strict_int).filter(|r| *r >= 0) else {
            return Some(v4_bad_request(
                method,
                "Invalid WorkingFactCommand: revision must be a non-negative integer",
                path,
                request_id,
            ));
        };
        let Some(next) = revision.checked_add(1) else {
            return Some(v4_bad_request(method, "Working facts revision is exhausted", path, request_id));
        };
        (revision, next)
    };

    if proposal.is_none() {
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
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    match routes.query("conversation.get", conv_payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Ok(_) => {}
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }

    let tenant = principal.and_then(|ctx| ctx.tenant_id.as_deref());
    let scope = ScopedRecord::new(owner_id as u64, tenant, conv_id, sha256_hex);
    let get_payload = scope.request();
    let row = match routes.query("record.get", get_payload.clone()).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };

    let (mut document, current_revision) = match scope.into_document(row) {
        Ok(current) => current,
        Err(error) => return Some(working_fact_record_problem(method, error, path, request_id)),
    };

    let existing_facts = document
        .get("facts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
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
    let proposed = proposal.as_ref().map_or(&[][..], |proposal| proposal.sources);
    let quoted =
        match QuotedSources::load(routes, owner_id, tenant, conv_id, &document, proposed).await {
            Ok(sources) => sources,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };

    let target_id = if let Some(proposal) = proposal {
        match proposal.apply(
            &mut facts_map,
            ProposalAuthor { subject: &subject_id, task: "", now_ms: now },
            || random_hex(16).map(|hex| format!("wf_{hex}")),
            |source| quoted.state(source),
            |source| quoted.quote(source).is_some(),
        ) {
            Ok(id) => id,
            Err(ProposalError::Invalid(message)) => {
                return Some(v4_bad_request(method, &message, path, request_id));
            }
            Err(ProposalError::Missing) => {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            Err(ProposalError::Conflict) => {
                return Some(v4_conflict(
                    method, "A source changed or is unavailable; acquire its current version", path, request_id,
                ));
            }
            Err(ProposalError::Forbidden) => {
                return Some(v4_forbidden(
                    method, "An agent cannot overwrite an owner-confirmed, corrected or retracted fact", path, request_id,
                ));
            }
            Err(ProposalError::InvalidSnapshot) => {
                return Some(v4_internal_error(method, "Working facts graph is invalid", path, request_id));
            }
            Err(ProposalError::AllocationFailed(message)) => {
                return Some(v4_internal_error(method, &message, path, request_id));
            }
        }
    } else {
        // Owner decision: confirm | correct | retract
        let identifier = parsed.get("id")?.as_str()?.to_owned();
        let note = parsed.get("note")?.as_str()?.to_owned();
        if !facts_map.contains_key(&identifier) {
            return Some(v4_not_found(method, "not_found", path, request_id));
        }
        if action == "confirm" {
            let projected_before = project_fact_graph(&facts_map, &quoted)?;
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
    tofu_memory::working_facts::prune_seals(&mut document, "file", "_fileSources");
    tofu_memory::working_facts::prune_seals(&mut document, "tool_result", "_toolSources");
    let mut write = match scope.prepare_write(document, expected_revision, sha256_hex) {
        Ok(write) => write,
        Err(error) => return Some(working_fact_record_problem(method, error, path, request_id)),
    };
    let put_payload = std::mem::take(&mut write.request);
    match routes.command("record.put", put_payload, Some(write.command_id.clone())).await {
        Ok(receipt) if write.matches_receipt(&receipt) => {}
        Ok(_) => {
            return Some(v4_internal_error(method, "Working facts write was not acknowledged", path, request_id));
        }
        Err(error) if error.code == "database_conflict" => {
            return Some(v4_conflict(
                method,
                "Working facts changed; reload before editing",
                path,
                request_id,
            ));
        }
        Err(error) => {
            let readback_confirmed = if matches!(
                error.code.as_str(),
                "database_timeout" | "database_busy" | "database_unavailable"
            ) {
                matches!(routes.query("record.get", get_payload).await,
                    Ok(record) if write.matches_readback(&record))
            } else {
                false
            };
            if !readback_confirmed {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }

    let projected_after = project_fact_graph(&facts_map, &quoted)?;
    let selected: Vec<Value> = projected_after
        .into_iter()
        .filter(|v| v.get("id").and_then(Value::as_str) == Some(target_id.as_str()))
        .collect();
    let data = json!({
        "schemaVersion": 1,
        "conversationId": conv_id,
        "revision": committed_revision,
        "facts": selected,
        "semantics": WORKING_FACTS_SEMANTICS,
    });
    Some(v4_json_response(method, StatusCode::OK, &data, request_id))
}

/// Recheck only the facts selected by an owned review and their dependencies.
pub(crate) async fn project_review_facts(
    routes: &NativeRoutes,
    owner: i64,
    tenant: Option<&str>,
    conversation: &str,
    ids: BTreeSet<String>,
) -> Result<Map<String, Value>, crate::routes::RouteStorageError> {
    if ids.is_empty() {
        return Ok(Map::new());
    }
    let scope = ScopedRecord::new(owner as u64, tenant, conversation, sha256_hex);
    let row = routes.query("record.get", scope.request()).await?;
    let mut document = match scope.into_document(row) {
        Ok((document, _)) => document,
        Err(RecordError::ScopeMismatch) => return Ok(Map::new()),
        Err(_) => return Err(crate::routes::RouteStorageError::new(
            "database_internal", "Working facts record is invalid", false, None, None,
        )),
    };
    let mut available = document.remove("facts")
        .and_then(|value| match value { Value::Object(map) => Some(map), _ => None })
        .unwrap_or_default();
    let mut selected = Map::new();
    let mut pending: Vec<_> = ids.into_iter().collect();
    while let Some(id) = pending.pop() {
        let Some(fact) = available.remove(&id) else { continue };
        if let Some(sources) = fact["sources"].as_array() {
            pending.extend(sources.iter().filter_map(|source| {
                if source["kind"] == "fact" {
                    source["id"].as_str().map(str::to_owned)
                } else {
                    None
                }
            }));
        }
        selected.insert(id, fact);
    }
    document.insert("facts".into(), Value::Object(selected));
    let quoted = QuotedSources::load(routes, owner, tenant, conversation, &document, &[]).await?;
    let facts = document["facts"].as_object().expect("selected fact graph");
    let view = project_fact_graph(facts, &quoted).ok_or_else(|| {
        crate::routes::RouteStorageError::new(
            "database_internal", "Working facts graph is invalid", false, None, None,
        )
    })?;
    Ok(view.into_iter().filter_map(|fact| Some((fact["id"].as_str()?.to_owned(), fact))).collect())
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
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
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
        Value::String(working_facts_records::CONSUMERS.to_owned()),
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
    list_payload.insert(working_facts_records::CONVERSATION.into(), json!(conv_id));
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
        Value::String(working_facts_records::FACTS.to_owned()),
    );
    facts_payload.insert("key".to_owned(), Value::String(scope_key));
    facts_payload.insert(working_facts_records::CONVERSATION.into(), json!(conv_id));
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
        let quoted = match QuotedSources::load(routes, owner_id, tenant, conv_id, value_obj, &[]).await {
            Ok(sources) => sources,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
        let projected = project_fact_graph(fmap, &quoted)?;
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
            let (mut status, src_reasons) = tofu_memory::working_facts::assess_dependency(fact.and_then(Value::as_object), p0, p1);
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

pub(crate) fn resolve_project_path(routes: &NativeRoutes, query: Option<&str>) -> PathBuf {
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
/// root before a merge can verify all source records without writes.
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

/// Run the split-store migrations the retired Python owner performed before
/// every memory/skill read. Idempotent and best-effort: failures leave data in
/// place, never turn the route into a missing upstream.
pub(crate) fn run_storage_migrations(data_dir: &Path, project_path: &Path) {
    let _ = tofu_memory::storage::migrate_project_flat_memories(project_path);
    let _ = tofu_memory::storage::migrate_server_store_packages(
        &data_dir.join("memories").join("global"),
        &data_dir.join("skills").join("global"),
    );
    let legacy_global = project_path.join(".tofu").join("skills").join("global");
    if let Ok(entries) = std::fs::read_dir(&legacy_global) {
        let skills_dir = data_dir.join("skills").join("global");
        for entry in entries.flatten() {
            let src = entry.path();
            if !src.is_dir() || !src.join("SKILL.md").is_file() {
                continue;
            }
            let dst = skills_dir.join(entry.file_name());
            if dst.exists() {
                continue;
            }
            let _ = std::fs::create_dir_all(&skills_dir);
            let _ = std::fs::rename(&src, &dst);
        }
    }
}

pub(crate) enum FrontmatterOutcome {
    Parsed(BTreeMap<String, Value>, String),
    Nested(BTreeMap<String, Value>, String),
}

impl FrontmatterOutcome {
    pub(crate) fn into_parts(self) -> (BTreeMap<String, Value>, String) {
        match self {
            Self::Parsed(meta, body) | Self::Nested(meta, body) => (meta, body),
        }
    }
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

        // Nested YAML uses the package metadata parser.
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
                let (meta, body) = tofu_memory::frontmatter::parse_frontmatter(text);
                return FrontmatterOutcome::Nested(meta.into_iter().collect(), body);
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
    Ok {
        record: Value,
        retained_frontmatter: BTreeMap<String, Value>,
        unrecognized_nested_frontmatter: bool,
    },
    Skip,
}

fn read_flat_memory_file(
    filepath: &Path,
    scope: &str,
    include_body: bool,
    include_filepath: bool,
) -> FlatFileOutcome {
    let Ok(link_meta) = std::fs::symlink_metadata(filepath) else {
        return FlatFileOutcome::Skip;
    };
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return FlatFileOutcome::Skip;
    }
    let Ok(text) = std::fs::read_to_string(filepath) else {
        return FlatFileOutcome::Skip;
    };
    project_flat_memory_file(&text, filepath, scope, include_body, include_filepath)
}

fn memory_source_revision_matches(expected: &Metadata, current: &Metadata) -> bool {
    let (Ok(expected_modified), Ok(current_modified)) = (expected.modified(), current.modified())
    else {
        return false;
    };
    if !current.is_file()
        || expected.len() != current.len()
        || expected_modified != current_modified
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return expected.dev() == current.dev()
            && expected.ino() == current.ino()
            && expected.ctime() == current.ctime()
            && expected.ctime_nsec() == current.ctime_nsec();
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return expected.creation_time() == current.creation_time();
    }
    #[cfg(not(any(unix, windows)))]
    true
}

fn flat_memory_revision_is_current(path: &Path, revision: &Metadata) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|current| memory_source_revision_matches(revision, &current))
}

#[derive(Debug)]
enum VersionedMemoryReadError {
    Unavailable,
    Changed,
}

fn read_versioned_flat_memory_file(
    filepath: &Path,
    scope: &str,
) -> Result<(FlatFileOutcome, Metadata), VersionedMemoryReadError> {
    use VersionedMemoryReadError::{Changed, Unavailable};
    let entry = std::fs::symlink_metadata(filepath).map_err(|_| Unavailable)?;
    if !entry.is_file() {
        return Err(Unavailable);
    }
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{open, Mode, OFlags};
        File::from(
            open(
                filepath,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| Unavailable)?,
        )
    };
    #[cfg(not(unix))]
    let mut file = File::open(filepath).map_err(|_| Unavailable)?;
    let revision = file.metadata().map_err(|_| Unavailable)?;
    if !memory_source_revision_matches(&entry, &revision) {
        return Err(Changed);
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|_| Unavailable)?;
    if text.len() as u64 != revision.len()
        || !flat_memory_revision_is_current(filepath, &revision)
    {
        return Err(Changed);
    }
    Ok((
        project_flat_memory_file(&text, filepath, scope, true, false),
        revision,
    ))
}

fn project_flat_memory_file(
    text: &str,
    filepath: &Path,
    scope: &str,
    include_body: bool,
    include_filepath: bool,
) -> FlatFileOutcome {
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
    let parsed = parse_frontmatter(text);
    let nested_frontmatter = matches!(&parsed, FrontmatterOutcome::Nested(..));
    let (mut meta, body) = parsed.into_parts();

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
    if include_filepath {
        record.insert(
            "filepath".to_owned(),
            Value::String(filepath.to_string_lossy().into_owned()),
        );
    }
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
    let unrecognized_nested_frontmatter = nested_frontmatter
        && (meta.is_empty()
            || meta.get("metadata").is_some_and(|value| !value.is_object())
            || meta.keys().any(|key| {
                !UPDATABLE_KEYS.contains(&key.as_str())
                    && !matches!(
                        key.as_str(),
                        "metadata"
                            | "allow_implicit_invocation"
                            | "requires_tools"
                            | "homepage"
                            | "created"
                            | "updated"
                            | "provenance"
                            | "recurrences"
                    )
            }));
    FlatFileOutcome::Ok {
        record: sort_json_value(&Value::Object(record)),
        retained_frontmatter: ["metadata", "allow_implicit_invocation", "requires_tools", "homepage"]
            .into_iter()
            .filter_map(|key| meta.remove(key).map(|value| (key.to_owned(), value)))
            .collect(),
        unrecognized_nested_frontmatter,
    }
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
    include_filepath: bool,
) -> Option<Vec<Value>> {
    run_storage_migrations(data_dir, project_path);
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
            match read_flat_memory_file(&filepath, store_scope, !summary, include_filepath) {
                FlatFileOutcome::Ok { record: mem, .. } => {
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
            }
        }
    }
    Some(memories)
}

/// Load active, enabled flat memories (with bodies) for BM25 search routes
/// (`routes/agents.rs` and `GET /api/v4/owner-memory`). Returns `None` to fall
/// through when legacy migration is pending.
pub(crate) fn load_eligible_flat_memories(
    routes: &NativeRoutes,
    project_override: Option<&Path>,
) -> Option<Vec<Map<String, Value>>> {
    let data_dir = routes.data_dir();
    let project_path = project_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| routes.project_root());
    let rows = scan_flat_memories(&data_dir, &project_path, "all", false, true)?;
    let eligible = rows
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .filter(|m| {
            m.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                && m.get("status").and_then(Value::as_str).unwrap_or("active") == "active"
        })
        .collect();
    Some(eligible)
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
        scan_flat_memories(&data_dir, &project_path, &scope, summary, false)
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
        run_storage_migrations(&data_dir, &project_path);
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
                return match read_flat_memory_file(&filepath, scope, true, false) {
                    FlatFileOutcome::Ok { record, .. } => ProbeOutcome::Found(record),
                    FlatFileOutcome::Skip => ProbeOutcome::NotFound,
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
        ProbeOutcome::NotFound | ProbeOutcome::Fallback => {
            Some(v4_not_found(method, "Memory not found", path, request_id))
        }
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
        scan_flat_memories(&data_dir, &project_path, "all", true, false)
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

// ── Shared Memory Time, Atomic I/O, Secret-Shape Scanner & Contracts ──

pub(crate) fn utc_iso_secs_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let dt = civil_from_unix_secs(dur.as_secs() as i64, 0);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

pub(crate) fn utc_iso_micros_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let dt = civil_from_unix_secs(dur.as_secs() as i64, dur.subsec_micros());
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, dt.microsecond
    )
}

pub(crate) fn write_text_file_atomic(
    path: &Path,
    content: &str,
    mode_0600: bool,
) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    stage_memory_write(parent, content, mode_0600)?
        .persist(path)
        .map_err(|error| error.error)?;
    Ok(())
}

fn stage_memory_write(
    dirpath: &Path,
    content: &str,
    mode_0600: bool,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".memory-").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if mode_0600 { 0o600 } else { 0o666 };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    let mut file = builder.tempfile_in(dirpath)?;
    #[cfg(unix)]
    if mode_0600 {
        use std::os::unix::fs::PermissionsExt;
        file.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(content.as_bytes())?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn replace_flat_memory_if_current(
    path: &Path,
    revision: &Metadata,
    content: &str,
) -> std::io::Result<bool> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let staged = stage_memory_write(parent, content, false)?;
    persist_flat_memory_if_current(path, revision, staged)
}

fn persist_flat_memory_if_current(
    path: &Path,
    revision: &Metadata,
    staged: tempfile::NamedTempFile,
) -> std::io::Result<bool> {
    if !flat_memory_revision_is_current(path, revision) {
        return Ok(false);
    }
    staged.persist(path).map_err(|error| error.error)?;
    Ok(true)
}

fn memory_revision_conflict(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "memory_revision_conflict",
        "Memory changed while the request was processing. Reload it and retry.",
        path,
        request_id,
    )
}

pub(super) fn memory_fs_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn invalidate_memory_listing_snapshot(data_dir: &Path, directory: &Path, scope: &str) {
    let canonical = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let material = format!("{}\0{}", canonical.to_string_lossy(), scope);
    let stem = &sha256_hex(material.as_bytes())[..32];
    let snap = data_dir
        .join("cache")
        .join("memory-listing")
        .join(format!("{stem}.json"));
    let _ = std::fs::remove_file(snap);
}

fn format_commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        let rem = s.len() - idx;
        if idx > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn py_repr_str(value: &str) -> String {
    let use_double = value.contains('\'') && !value.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn json_is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn is_bearer_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn is_secret_key_name(lower: &str) -> bool {
    matches!(
        lower,
        "access_token"
            | "access-token"
            | "accesstoken"
            | "refresh_token"
            | "refresh-token"
            | "refreshtoken"
            | "authorization"
            | "password"
            | "passwd"
            | "secret"
            | "cookie"
            | "credential"
            | "session_id"
            | "session-id"
            | "sessionid"
            | "sso_id"
            | "sso-id"
            | "ssoid"
            | "ticket"
            | "api_key"
            | "api-key"
            | "apikey"
    ) || (lower.ends_with("token") && lower.len() <= 69)
}

fn scan_text_secret_shapes(text: &str) -> Vec<(String, usize)> {
    let bytes = text.as_bytes();
    let mut raw: Vec<(String, usize)> = Vec::new();

    // Pattern 1: `(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}`
    let mut i = 0usize;
    while i + 6 < bytes.len() {
        if bytes[i..i + 6].eq_ignore_ascii_case(b"bearer") {
            let word_start_ok =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if word_start_ok {
                let mut j = i + 6;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j > i + 6 {
                    let tok_start = j;
                    while j < bytes.len() && is_bearer_token_byte(bytes[j]) {
                        j += 1;
                    }
                    if j - tok_start >= 8 {
                        raw.push(("bearer".to_owned(), i));
                        i = j;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    // Pattern 2: `(?ix)(["']?<secret-key>["']?\s*[:=]\s*["']?)([^"'\s,;}]+)`
    let mut k = 0usize;
    while k < bytes.len() {
        if bytes[k] == b':' || bytes[k] == b'=' {
            // Check RHS has at least one non-delimiter value char.
            let mut r = k + 1;
            while r < bytes.len() && bytes[r].is_ascii_whitespace() {
                r += 1;
            }
            if r < bytes.len() && (bytes[r] == b'"' || bytes[r] == b'\'') {
                r += 1;
            }
            let rhs_ok = r < bytes.len()
                && !bytes[r].is_ascii_whitespace()
                && !matches!(bytes[r], b'"' | b'\'' | b',' | b';' | b'}');
            if rhs_ok {
                // Walk left across optional whitespace and closing quote.
                let mut l = k;
                while l > 0 && bytes[l - 1].is_ascii_whitespace() {
                    l -= 1;
                }
                if l > 0 && (bytes[l - 1] == b'"' || bytes[l - 1] == b'\'') {
                    l -= 1;
                }
                let key_end = l;
                while l > 0
                    && (bytes[l - 1].is_ascii_alphanumeric()
                        || bytes[l - 1] == b'_'
                        || bytes[l - 1] == b'-')
                {
                    l -= 1;
                }
                if l < key_end {
                    let candidate = text[l..key_end].to_ascii_lowercase();
                    // Check exact key or suffix match (up to 64 prefix chars + "token").
                    let mut matched_key: Option<(String, usize)> = None;
                    if is_secret_key_name(&candidate) {
                        let start = if l > 0 && (bytes[l - 1] == b'"' || bytes[l - 1] == b'\'') {
                            l - 1
                        } else {
                            l
                        };
                        matched_key = Some((candidate, start));
                    } else if candidate.ends_with("token") {
                        let keep = candidate.len().min(69);
                        let sub_start = key_end - keep;
                        let sub = &candidate[candidate.len() - keep..];
                        if is_secret_key_name(sub) {
                            matched_key = Some((sub.to_owned(), sub_start));
                        }
                    } else {
                        for exact in [
                            "access_token",
                            "access-token",
                            "accesstoken",
                            "refresh_token",
                            "refresh-token",
                            "refreshtoken",
                            "authorization",
                            "password",
                            "passwd",
                            "secret",
                            "cookie",
                            "credential",
                            "session_id",
                            "session-id",
                            "sessionid",
                            "sso_id",
                            "sso-id",
                            "ssoid",
                            "ticket",
                            "api_key",
                            "api-key",
                            "apikey",
                        ] {
                            if candidate.ends_with(exact) {
                                matched_key = Some((exact.to_owned(), key_end - exact.len()));
                                break;
                            }
                        }
                    }
                    if let Some((key_name, match_start)) = matched_key {
                        raw.push((key_name, match_start));
                    }
                }
            }
        }
        k += 1;
    }

    raw.sort_by_key(|(_, byte_offset)| *byte_offset);
    raw
}

/// Mirror `packages/tofu-memory/src/redact.rs:secret_findings`.
pub(crate) fn secret_findings(fields: &Map<String, Value>) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (field, value) in fields {
        let texts: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for text in texts {
            for (key, byte_offset) in scan_text_secret_shapes(text) {
                let line = text[..byte_offset].bytes().filter(|&b| b == b'\n').count() + 1;
                let label = format!("{field}: {key} (line {line})");
                if seen.insert(label.clone()) {
                    findings.push(label);
                }
            }
        }
    }
    findings
}

/// Mirror `packages/tofu-memory/src/redact.rs:refusal_message`.
pub(crate) fn secret_refusal_message(findings: &[String]) -> String {
    format!(
        "Refused: memory text must not contain credentials, and these look like \
         key/value credentials: {}. Remove the value and name where it lives instead, \
         for example \"the API key is the credential vault entry github_token\"; \
         a placeholder in key: value form is refused too.",
        findings.join("; ")
    )
}

fn bounded_text(
    value: &Value,
    field: &str,
    max_chars: usize,
    allow_blank: bool,
    single_line: bool,
) -> Result<String, String> {
    let Some(s) = value.as_str() else {
        return Err(format!("{field} must be a string"));
    };
    if !allow_blank && s.trim().is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if s.chars().count() > max_chars {
        return Err(format!(
            "{field} exceeds the {}-character limit",
            format_commas(max_chars)
        ));
    }
    if single_line && (s.contains('\n') || s.contains('\r')) {
        return Err(format!("{field} must be a single line"));
    }
    Ok(s.to_owned())
}

fn validate_memory_id_strict(value: &Value, field: &str) -> Result<String, String> {
    let s = bounded_text(value, field, MEMORY_ID_MAX_CHARS, false, false)?;
    if s.len() > MEMORY_ID_MAX_BYTES {
        return Err(format!(
            "{field} exceeds the {MEMORY_ID_MAX_BYTES}-byte UTF-8 limit"
        ));
    }
    if s.contains('\0') || s.contains('/') || s.contains('\\') || s == "." || s == ".." {
        return Err(format!("{field} must be a filesystem basename"));
    }
    Ok(s)
}

fn normalize_memory_tags(
    tags: &Value,
    allow_none: bool,
    field: &str,
) -> Result<Option<Vec<String>>, String> {
    if tags.is_null() {
        return Ok(if allow_none { None } else { Some(Vec::new()) });
    }
    let Some(arr) = tags.as_array() else {
        return Err(format!("{field} must be an array of strings"));
    };
    if arr.len() > MEMORY_TAG_MAX_ITEMS {
        return Err(format!(
            "{field} exceeds the {MEMORY_TAG_MAX_ITEMS}-item limit"
        ));
    }
    let mut normalized = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for (idx, tag) in arr.iter().enumerate() {
        let item_field = format!("{field}[{idx}]");
        let val = bounded_text(tag, &item_field, MEMORY_TAG_MAX_CHARS, false, true)?;
        if val.contains(',') {
            return Err(format!("{item_field} must not contain a comma"));
        }
        if !seen.insert(val.clone()) {
            return Err(format!(
                "{field} contains duplicate value {}",
                py_repr_str(&val)
            ));
        }
        normalized.push(val);
    }
    Ok(Some(normalized))
}

fn normalize_memory_trigger(trigger: &Value) -> Result<String, String> {
    let text = bounded_text(trigger, "trigger", MEMORY_TRIGGER_MAX_CHARS, true, true)?;
    Ok(text.trim().to_owned())
}

fn normalize_superseded_by(value: &Value, field: &str) -> Result<Map<String, Value>, String> {
    let Some(obj) = value.as_object() else {
        return Err(format!("{field} must be an object"));
    };
    if obj.is_empty() {
        return Err(format!("{field} must be an object"));
    }
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let shape: &[&str] = if keys == ["item_id"] {
        &["item_id"]
    } else if keys == ["at", "conversation_id", "turn_id"] {
        &["conversation_id", "turn_id", "at"]
    } else if keys == ["evidence"] {
        &["evidence"]
    } else {
        return Err(format!(
            "{field} must be exactly one of {{item_id}}, \
             {{conversation_id, turn_id, at}} or {{evidence}}"
        ));
    };
    let mut out = Map::new();
    for &key in shape {
        let val = bounded_text(
            &obj[key],
            &format!("{field}.{key}"),
            MEMORY_POINTER_MAX_CHARS,
            false,
            false,
        )?;
        out.insert(key.to_owned(), Value::String(val));
    }
    Ok(out)
}

fn normalize_memory_lifecycle(updates: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let status = updates.get("status").and_then(Value::as_str).unwrap_or("");
    if !MEMORY_STATUSES.contains(&status) {
        return Err(format!(
            "status must be one of {}",
            MEMORY_STATUSES.join(", ")
        ));
    }
    if status == "active" {
        if json_is_truthy(updates.get("status_reason"))
            || json_is_truthy(updates.get("superseded_by"))
        {
            return Err("An active lesson has no status_reason or superseded_by".to_owned());
        }
        let mut out = Map::new();
        out.insert("status".to_owned(), Value::String("active".to_owned()));
        out.insert("status_reason".to_owned(), Value::Null);
        out.insert("superseded_by".to_owned(), Value::Null);
        return Ok(out);
    }
    let reason = updates
        .get("status_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !MEMORY_STATUS_REASONS.contains(&reason) {
        return Err(format!(
            "status_reason must be one of {}",
            MEMORY_STATUS_REASONS.join(", ")
        ));
    }
    let Some(superseded) = updates.get("superseded_by").filter(|v| !v.is_null()) else {
        return Err(format!(
            "A {status} lesson needs superseded_by: the item, owner Turn or \
             evidence that replaced it"
        ));
    };
    let pointer = normalize_superseded_by(superseded, "superseded_by")?;
    let mut out = Map::new();
    out.insert("status".to_owned(), Value::String(status.to_owned()));
    out.insert("status_reason".to_owned(), Value::String(reason.to_owned()));
    out.insert("superseded_by".to_owned(), Value::Object(pointer));
    Ok(out)
}

fn normalize_memory_updates(parsed: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let mut normalized = parsed.clone();
    for (field, limit, allow_blank, single_line) in [
        ("name", MEMORY_NAME_MAX_CHARS, false, true),
        ("description", MEMORY_DESCRIPTION_MAX_CHARS, true, true),
        ("body", MEMORY_BODY_MAX_CHARS, true, false),
    ] {
        if let Some(val) = normalized.get(field) {
            let cleaned = bounded_text(val, field, limit, allow_blank, single_line)?;
            normalized.insert(field.to_owned(), Value::String(cleaned));
        }
    }
    if let Some(tags) = normalized.get("tags") {
        let cleaned = normalize_memory_tags(tags, false, "tags")?.unwrap_or_default();
        normalized.insert(
            "tags".to_owned(),
            Value::Array(cleaned.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(trigger) = normalized.get("trigger") {
        let cleaned = normalize_memory_trigger(trigger)?;
        normalized.insert("trigger".to_owned(), Value::String(cleaned));
    }
    for field in ["requires_bins", "requires_env"] {
        if let Some(val) = normalized.get(field) {
            let cleaned = normalize_memory_tags(val, false, field)?.unwrap_or_default();
            normalized.insert(
                field.to_owned(),
                Value::Array(cleaned.into_iter().map(Value::String).collect()),
            );
        }
    }
    if let Some(enabled) = normalized.get("enabled") {
        if !enabled.is_boolean() {
            return Err("enabled must be a boolean".to_owned());
        }
    }
    if let Some(sensitive) = normalized.get("sensitive") {
        if !sensitive.is_boolean() {
            return Err("sensitive must be a boolean".to_owned());
        }
    }
    if normalized.contains_key("status")
        || normalized.contains_key("status_reason")
        || normalized.contains_key("superseded_by")
    {
        let lifecycle = normalize_memory_lifecycle(&normalized)?;
        for (k, v) in lifecycle {
            normalized.insert(k, v);
        }
    }
    normalized.remove("provenance");
    Ok(normalized)
}

fn normalize_merge_memory_ids(value: &Value) -> Result<Vec<String>, String> {
    let Some(arr) = value.as_array() else {
        return Err("memory_ids must be an array of memory IDs".to_owned());
    };
    if arr.len() < 2 {
        return Err("merge_memories requires at least 2 memory IDs".to_owned());
    }
    if arr.len() > MEMORY_MERGE_MAX_ITEMS {
        return Err(format!(
            "merge_memories accepts at most {MEMORY_MERGE_MAX_ITEMS} memory IDs"
        ));
    }
    let mut normalized = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let id = validate_memory_id_strict(item, &format!("memory_ids[{idx}]"))?;
        seen.insert(id.clone());
        normalized.push(id);
    }
    if seen.len() != normalized.len() {
        return Err("memory_ids must be unique".to_owned());
    }
    Ok(normalized)
}

fn make_memory_id(name: &str) -> String {
    let lowered = name.to_lowercase();
    let mut filtered = String::with_capacity(lowered.len());
    for ch in lowered.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch.is_whitespace() {
            filtered.push(ch);
        }
    }
    let mut underscored = String::with_capacity(filtered.len());
    let mut in_ws = false;
    for ch in filtered.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                underscored.push('_');
                in_ws = true;
            }
        } else {
            underscored.push(ch);
            in_ws = false;
        }
    }
    let trimmed = underscored.trim_matches('_');
    let bounded = truncate_utf8(trimmed, MEMORY_GENERATED_ID_MAX_BYTES);
    let safe = bounded.trim_end_matches(['_', '-']);
    if safe.is_empty() {
        random_hex(4).unwrap_or_else(|_| format!("{:08x}", now_millis() as u32))
    } else {
        safe.to_owned()
    }
}

fn collision_memory_id(base: &str, counter: usize) -> String {
    let suffix = format!("_{counter}");
    let prefix_budget = MEMORY_GENERATED_ID_MAX_BYTES.saturating_sub(suffix.len());
    let prefix = truncate_utf8(base, prefix_budget).trim_end_matches(['_', '-']);
    format!("{prefix}{suffix}")
}

fn allocate_memory_id(
    dirpath: &Path,
    base_id: &str,
    mut counter: usize,
) -> (String, PathBuf, usize) {
    loop {
        let candidate = if counter == 0 {
            base_id.to_owned()
        } else {
            collision_memory_id(base_id, counter)
        };
        let path = dirpath.join(format!("{candidate}.md"));
        if std::fs::symlink_metadata(&path).is_err()
            && std::fs::symlink_metadata(dirpath.join(&candidate)).is_err()
        {
            return (candidate, path, counter);
        }
        counter += 1;
    }
}

fn publish_new_memory_file(
    dirpath: &Path,
    base_id: &str,
    content: &str,
) -> std::io::Result<(String, PathBuf)> {
    let candidate = allocate_memory_id(dirpath, base_id, 0);
    let staged = stage_memory_write(dirpath, content, false)?;
    persist_new_memory_file(dirpath, base_id, staged, candidate)
}

fn persist_new_memory_file(
    dirpath: &Path,
    base_id: &str,
    mut staged: tempfile::NamedTempFile,
    mut candidate: (String, PathBuf, usize),
) -> std::io::Result<(String, PathBuf)> {
    loop {
        match staged.persist_noclobber(&candidate.1) {
            Ok(_) => return Ok((candidate.0, candidate.1)),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                staged = error.file;
                candidate = allocate_memory_id(dirpath, base_id, candidate.2 + 1);
            }
            Err(error) => return Err(error.error),
        }
    }
}

fn write_py_json(value: &Value, sort_keys: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, sort_keys, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            if sort_keys {
                keys.sort_unstable();
            }
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                if let Ok(encoded) = serde_json::to_string(key) {
                    out.push_str(&encoded);
                }
                out.push_str(": ");
                write_py_json(&map[key], sort_keys, out);
            }
            out.push('}');
        }
    }
}

fn json_object_line(value: &Map<String, Value>) -> String {
    let mut parts = Vec::with_capacity(value.len());
    for (key, item) in value {
        let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
        let mut item_json = String::new();
        write_py_json(item, false, &mut item_json);
        let escaped = item_json.replace('{', "\\u007b").replace('}', "\\u007d");
        parts.push(format!("{key_json}: {escaped}"));
    }
    format!("{{{}}}", parts.join(", "))
}

fn is_active_lesson_map(mem: &Map<String, Value>) -> bool {
    match mem.get("status") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty() || s == "active",
        _ => false,
    }
}

fn serialize_memory_markdown(
    mem: &Map<String, Value>,
    retained_frontmatter: Option<&BTreeMap<String, Value>>,
) -> (String, String) {
    let stamp = utc_iso_secs_now();
    let mut lines: Vec<String> = Vec::with_capacity(16);
    lines.push("---".to_owned());

    let push_entry = |lines: &mut Vec<String>, key: &str, val: &Value| match val {
        Value::Bool(b) => lines.push(format!("{key}: {}", if *b { "true" } else { "false" })),
        Value::Object(obj) => lines.push(format!("{key}: {}", json_object_line(obj))),
        Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(|v| value_as_py_str(Some(v))).collect();
            lines.push(format!("{key}: [{}]", inner.join(", ")));
        }
        other => lines.push(format!("{key}: {}", value_as_py_str(Some(other)))),
    };

    push_entry(
        &mut lines,
        "name",
        mem.get("name")
            .unwrap_or(&Value::String("Untitled Memory".to_owned())),
    );
    push_entry(
        &mut lines,
        "description",
        mem.get("description")
            .unwrap_or(&Value::String(String::new())),
    );
    push_entry(
        &mut lines,
        "enabled",
        mem.get("enabled").unwrap_or(&Value::Bool(true)),
    );
    push_entry(
        &mut lines,
        "tags",
        mem.get("tags").unwrap_or(&Value::Array(Vec::new())),
    );
    push_entry(
        &mut lines,
        "created",
        mem.get("created").unwrap_or(&Value::String(stamp.clone())),
    );
    push_entry(&mut lines, "updated", &Value::String(stamp.clone()));

    for key in ["trigger", "requires_bins", "requires_env"] {
        if let Some(val) = mem.get(key).filter(|v| json_is_truthy(Some(v))) {
            push_entry(&mut lines, key, val);
        }
    }
    if json_is_truthy(mem.get("sensitive")) {
        push_entry(&mut lines, "sensitive", &Value::Bool(true));
    }
    if !is_active_lesson_map(mem) {
        if let Some(status) = mem.get("status") {
            push_entry(&mut lines, "status", status);
        }
        for key in ["status_reason", "superseded_by"] {
            if let Some(val) = mem.get(key).filter(|v| json_is_truthy(Some(v))) {
                push_entry(&mut lines, key, val);
            }
        }
    }
    for key in ["provenance", "recurrences"] {
        if let Some(val) = mem.get(key).filter(|v| json_is_truthy(Some(v))) {
            push_entry(&mut lines, key, val);
        }
    }
    if let Some(retained_frontmatter) = retained_frontmatter {
        for (key, value) in retained_frontmatter {
            match (key.as_str(), value) {
                ("allow_implicit_invocation", Value::Bool(_)) => {
                    push_entry(&mut lines, key, value);
                }
                ("homepage" | "requires_tools", Value::String(text))
                    if !text.contains(['\r', '\n', '"']) =>
                {
                    lines.push(format!(r#"{key}: "{text}""#));
                }
                ("requires_tools", Value::Array(tools))
                    if tools.iter().all(|tool| {
                        tool.as_str().is_some_and(|name| {
                            !name.is_empty()
                                && name.trim() == name
                                && !name.contains([',', '\r', '\n', '\'', '"'])
                        })
                    }) =>
                {
                    push_entry(&mut lines, key, value);
                }
                _ => {
                    // An indented JSON value is valid YAML and preserves the parsed type.
                    lines.push(format!("{key}:"));
                    lines.push(format!("  {value}"));
                }
            }
        }
    }
    lines.push("---".to_owned());
    let body = mem.get("body").and_then(Value::as_str).unwrap_or("");
    let content = format!("{}\n\n{}\n", lines.join("\n"), body);
    (content, stamp)
}

fn build_write_provenance(
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    ctx: &AuthContext,
    owner_id: i64,
) -> Map<String, Value> {
    let human =
        crate::routes::config_surface::is_human_ui_request(headers, query, peer_ip, ctx, owner_id);
    let mut prov = Map::new();
    prov.insert(
        "source_class".to_owned(),
        Value::String(
            if human {
                "owner_stated"
            } else {
                "agent_report"
            }
            .to_owned(),
        ),
    );
    prov.insert("via".to_owned(), Value::String("api".to_owned()));
    prov.insert("at".to_owned(), Value::String(utc_iso_secs_now()));
    prov
}

fn edited_provenance(target: &Map<String, Value>, edit: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(prov)) = target.get("provenance") {
        for (k, v) in prov {
            if !k.starts_with("edited_") {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in edit {
        out.insert(format!("edited_{k}"), v.clone());
    }
    out
}

fn package_guard_message(memory_id: &str, op: &str) -> String {
    format!(
        "Cannot {op} '{memory_id}': it is an installed skill package, not a memory. \
         Skill packages are managed by the user in the Settings → Skills tab; \
         use load_skill to load one."
    )
}

fn auto_derive_description(description: String, body: &str) -> String {
    if !description.trim().is_empty() {
        return description;
    }
    for raw_line in body.split('\n') {
        let line = raw_line.trim().trim_start_matches('#').trim();
        if !line.is_empty() && line.chars().count() >= 10 {
            return line.chars().take(120).collect();
        }
    }
    description
}

fn prepare_new_memory_record(
    name: String,
    description: String,
    body: String,
    tags: Vec<String>,
    scope: String,
    provenance: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut scan_fields = Map::new();
    scan_fields.insert("name".to_owned(), Value::String(name.clone()));
    scan_fields.insert("description".to_owned(), Value::String(description.clone()));
    scan_fields.insert("trigger".to_owned(), Value::String(String::new()));
    scan_fields.insert("body".to_owned(), Value::String(body.clone()));
    scan_fields.insert(
        "tags".to_owned(),
        Value::Array(tags.iter().cloned().map(Value::String).collect()),
    );
    let findings = secret_findings(&scan_fields);
    if !findings.is_empty() {
        return Err(secret_refusal_message(&findings));
    }

    let final_desc = auto_derive_description(description, &body);
    let now = utc_iso_secs_now();
    let mut mem = Map::new();
    mem.insert("id".to_owned(), Value::String(make_memory_id(&name)));
    mem.insert("name".to_owned(), Value::String(name));
    mem.insert("description".to_owned(), Value::String(final_desc));
    mem.insert("trigger".to_owned(), Value::String(String::new()));
    mem.insert("enabled".to_owned(), Value::Bool(true));
    mem.insert(
        "tags".to_owned(),
        Value::Array(tags.into_iter().map(Value::String).collect()),
    );
    mem.insert("requires_bins".to_owned(), Value::Array(Vec::new()));
    mem.insert("requires_env".to_owned(), Value::Array(Vec::new()));
    mem.insert("created".to_owned(), Value::String(now.clone()));
    mem.insert("updated".to_owned(), Value::String(now));
    mem.insert("body".to_owned(), Value::String(body));
    mem.insert("scope".to_owned(), Value::String(scope));
    mem.insert("status".to_owned(), Value::String("active".to_owned()));
    mem.insert("status_reason".to_owned(), Value::String(String::new()));
    mem.insert("superseded_by".to_owned(), Value::Object(Map::new()));
    mem.insert("provenance".to_owned(), Value::Object(provenance));
    mem.insert("sensitive".to_owned(), Value::Bool(false));
    mem.insert("recurrences".to_owned(), Value::Object(Map::new()));
    mem.insert("is_package".to_owned(), Value::Bool(false));
    mem.insert("package_dir".to_owned(), Value::String(String::new()));
    Ok(mem)
}

fn target_memory_dir(data_dir: &Path, project_path: &Path, scope: &str) -> PathBuf {
    if scope == "global" {
        data_dir.join("memories").join("global")
    } else {
        project_path.join(".tofu").join("memories")
    }
}

enum LocatedMemory {
    Flat {
        filepath: PathBuf,
        scope: &'static str,
        record: Map<String, Value>,
        retained_frontmatter: BTreeMap<String, Value>,
        revision: Metadata,
    },
    Package {
        directory: PathBuf,
        scope: &'static str,
    },
    NotFound,
    Fallback,
    RevisionConflict,
}

struct FlatMemoryMergeSource {
    id: String,
    path: PathBuf,
    scope: &'static str,
    record: Map<String, Value>,
    revision: Metadata,
}

impl FlatMemoryMergeSource {
    fn remove_if_current(&self) -> bool {
        flat_memory_revision_is_current(&self.path, &self.revision)
            && std::fs::remove_file(&self.path).is_ok()
    }
}

fn locate_flat_memory(data_dir: &Path, project_path: &Path, memory_id: &str) -> LocatedMemory {
    run_storage_migrations(data_dir, project_path);
    locate_flat_memory_on_disk(data_dir, project_path, memory_id, FlatMemoryLookup::Ordinary)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlatMemoryLookup {
    Ordinary,
    MergeSource,
}

fn locate_flat_memory_on_disk(
    data_dir: &Path,
    project_path: &Path,
    memory_id: &str,
    lookup: FlatMemoryLookup,
) -> LocatedMemory {
    let global_pkg = data_dir.join("skills").join("global").join(memory_id);
    if global_pkg.is_dir() && global_pkg.join("SKILL.md").is_file() {
        return LocatedMemory::Package {
            directory: global_pkg,
            scope: "global",
        };
    }
    let candidates = [
        (
            data_dir
                .join("memories")
                .join("global")
                .join(format!("{memory_id}.md")),
            "global",
        ),
        (
            project_path
                .join(".tofu")
                .join("memories")
                .join(format!("{memory_id}.md")),
            "project",
        ),
    ];
    for (filepath, scope) in candidates {
        let exists = match lookup {
            FlatMemoryLookup::Ordinary => filepath.exists(),
            FlatMemoryLookup::MergeSource => match std::fs::symlink_metadata(&filepath) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => return LocatedMemory::Fallback,
            },
        };
        if !exists {
            continue;
        }
        let (record, revision) = match read_versioned_flat_memory_file(&filepath, scope) {
            Ok(snapshot) => snapshot,
            Err(VersionedMemoryReadError::Changed) => return LocatedMemory::RevisionConflict,
            Err(VersionedMemoryReadError::Unavailable) => {
                return match lookup {
                    FlatMemoryLookup::Ordinary => LocatedMemory::NotFound,
                    FlatMemoryLookup::MergeSource => LocatedMemory::Fallback,
                };
            }
        };
        return match record {
            // The merge replaces its sources and cannot discard unrecognized fields.
            FlatFileOutcome::Ok { unrecognized_nested_frontmatter: true, .. }
                if lookup == FlatMemoryLookup::MergeSource => LocatedMemory::Fallback,
            FlatFileOutcome::Ok { record: Value::Object(record), retained_frontmatter, .. } => {
                LocatedMemory::Flat { filepath, scope, record, retained_frontmatter, revision }
            }
            FlatFileOutcome::Ok { .. } | FlatFileOutcome::Skip
                if lookup == FlatMemoryLookup::MergeSource => LocatedMemory::Fallback,
            FlatFileOutcome::Ok { .. } | FlatFileOutcome::Skip => LocatedMemory::NotFound,
        };
    }
    let proj_pkg = project_path.join(".tofu").join("skills").join(memory_id);
    if proj_pkg.is_dir() && proj_pkg.join("SKILL.md").is_file() {
        return LocatedMemory::Package {
            directory: proj_pkg,
            scope: "project",
        };
    }
    LocatedMemory::NotFound
}

/// Load all enabled, eligible flat lessons (including inactive/disproved/superseded
/// and sensitive lessons) for `GET /api/v4/owner-memory`. Returns `None` when
/// a legacy store migration is pending.
pub(crate) fn load_all_lesson_records(
    data_dir: &Path,
    project_path: &Path,
    body_char_limit: usize,
) -> Option<Vec<Map<String, Value>>> {
    let rows = scan_flat_memories(data_dir, project_path, "all", false, false)?;
    let mut lessons = Vec::new();
    for val in rows {
        let Value::Object(mut m) = val else {
            continue;
        };
        let enabled = m.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let eligible = m.get("eligible").and_then(Value::as_bool).unwrap_or(true);
        let is_pkg = m
            .get("is_package")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enabled || !eligible || is_pkg {
            continue;
        }
        let sensitive = m.get("sensitive").and_then(Value::as_bool).unwrap_or(false);
        if sensitive {
            m.insert("body".to_owned(), Value::String(String::new()));
        } else if let Some(body) = m.get("body").and_then(Value::as_str) {
            if body.chars().count() > body_char_limit {
                let truncated: String = body.chars().take(body_char_limit).collect();
                m.insert("body".to_owned(), Value::String(truncated));
            }
        }
        lessons.push(m);
    }
    Some(lessons)
}

/// Find one flat lesson by id for `GET /api/v4/owner-memory/{item_id}`.
/// Returns `Ok(Some(map))` if found, `Ok(None)` if absent or package, or `Err(())`
/// when a legacy store migration is pending.
pub(crate) fn find_lesson_by_id(
    data_dir: &Path,
    project_path: &Path,
    memory_id: &str,
) -> Result<Option<Map<String, Value>>, ()> {
    if !validate_memory_id(memory_id) {
        return Ok(None);
    }
    match locate_flat_memory(data_dir, project_path, memory_id) {
        LocatedMemory::Flat { record, .. } => Ok(Some(record)),
        LocatedMemory::Package { .. }
        | LocatedMemory::NotFound
        | LocatedMemory::RevisionConflict => Ok(None),
        LocatedMemory::Fallback => Err(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_create_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let ctx = principal?;
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["name", "description", "body", "tags", "scope"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let name_val = parsed
        .get("name")
        .cloned()
        .unwrap_or_else(|| Value::String("Untitled".to_owned()));
    let desc_val = parsed
        .get("description")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let body_val = parsed
        .get("body")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let tags_val = parsed.get("tags").cloned().unwrap_or(Value::Null);
    let scope_val = parsed
        .get("scope")
        .cloned()
        .unwrap_or_else(|| Value::String("global".to_owned()));

    let name = match bounded_text(&name_val, "name", MEMORY_NAME_MAX_CHARS, false, true) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let description = match bounded_text(
        &desc_val,
        "description",
        MEMORY_DESCRIPTION_MAX_CHARS,
        true,
        true,
    ) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let body_text = match bounded_text(&body_val, "body", MEMORY_BODY_MAX_CHARS, true, false) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let tags = match normalize_memory_tags(&tags_val, false, "tags") {
        Ok(v) => v.unwrap_or_default(),
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let scope = match scope_val.as_str() {
        Some(s @ ("global" | "project")) => s.to_owned(),
        _ => {
            return Some(v4_bad_request(
                method,
                "scope must be 'global' or 'project'",
                path,
                request_id,
            ));
        }
    };
    let prov = build_write_provenance(headers, query, peer_ip, ctx, owner_id);
    let mut record =
        match prepare_new_memory_record(name, description, body_text, tags, scope.clone(), prov) {
            Ok(rec) => rec,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };

    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    enum WriteOutcome {
        Created(Value),
        IoError(String),
    }

    let outcome = tokio::task::spawn_blocking(move || {
        run_storage_migrations(&data_dir, &project_path);
        let dirpath = target_memory_dir(&data_dir, &project_path, &scope);
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        if let Err(err) = std::fs::create_dir_all(&dirpath) {
            return WriteOutcome::IoError(err.to_string());
        }
        let base_id = record
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("memory")
            .to_owned();
        let (md, stamp) = serialize_memory_markdown(&record, None);
        let (final_id, _) = match publish_new_memory_file(&dirpath, &base_id, &md) {
            Ok(result) => result,
            Err(err) => return WriteOutcome::IoError(err.to_string()),
        };
        record.insert("id".to_owned(), Value::String(final_id));
        record.insert("updated".to_owned(), Value::String(stamp));
        invalidate_memory_listing_snapshot(&data_dir, &dirpath, &scope);
        WriteOutcome::Created(Value::Object(record))
    })
    .await
    .ok()?;

    match outcome {
        WriteOutcome::Created(val) => Some(v4_json_response(
            method,
            StatusCode::CREATED,
            &val,
            request_id,
        )),
        WriteOutcome::IoError(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_update_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    memory_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let ctx = principal?;
    let parsed = match parse_json_body(body, headers, true, true, None) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let id_clean =
        match validate_memory_id_strict(&Value::String(memory_id.to_owned()), "memory_id") {
            Ok(id) => id,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
    let updates = match normalize_memory_updates(&parsed) {
        Ok(u) => u,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let mut content_scan = Map::new();
    for key in CONTENT_KEYS {
        if let Some(val) = updates.get(key) {
            content_scan.insert(key.to_owned(), val.clone());
        }
    }
    let findings = secret_findings(&content_scan);
    if !findings.is_empty() {
        return Some(v4_bad_request(
            method,
            &secret_refusal_message(&findings),
            path,
            request_id,
        ));
    }

    let edit_prov = build_write_provenance(headers, query, peer_ip, ctx, owner_id);
    let data_dir = routes.data_dir();
    let project_path = parsed
        .get("project_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| resolve_project_path(routes, query));

    enum UpdateOutcome {
        Updated(Value),
        NotFound,
        BadRequest(String),
        Fallback,
        RevisionConflict,
        IoError(String),
    }

    let outcome = tokio::task::spawn_blocking(move || {
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        let (filepath, scope, mut target, retained_frontmatter, revision) =
            match locate_flat_memory(&data_dir, &project_path, &id_clean) {
                LocatedMemory::Flat {
                    filepath,
                    scope,
                    record,
                    retained_frontmatter,
                    revision,
                } => (filepath, scope, record, retained_frontmatter, revision),
                LocatedMemory::Package { .. } => {
                    return UpdateOutcome::BadRequest(package_guard_message(&id_clean, "update"));
                }
                LocatedMemory::NotFound => return UpdateOutcome::NotFound,
                LocatedMemory::Fallback => return UpdateOutcome::Fallback,
                LocatedMemory::RevisionConflict => return UpdateOutcome::RevisionConflict,
            };
        let mut touched = false;
        for key in UPDATABLE_KEYS {
            if let Some(val) = updates.get(key) {
                target.insert(key.to_owned(), val.clone());
                touched = true;
            }
        }
        if !edit_prov.is_empty() && touched {
            let next_prov = edited_provenance(&target, &edit_prov);
            target.insert("provenance".to_owned(), Value::Object(next_prov));
        }
        let (md, stamp) = serialize_memory_markdown(&target, Some(&retained_frontmatter));
        target.insert("updated".to_owned(), Value::String(stamp));
        match replace_flat_memory_if_current(&filepath, &revision, &md) {
            Ok(true) => {}
            Ok(false) => return UpdateOutcome::RevisionConflict,
            Err(err) => return UpdateOutcome::IoError(err.to_string()),
        }
        if let Some(parent) = filepath.parent() {
            invalidate_memory_listing_snapshot(&data_dir, parent, scope);
        }
        UpdateOutcome::Updated(Value::Object(target))
    })
    .await
    .ok()?;

    match outcome {
        UpdateOutcome::Updated(val) => {
            Some(v4_json_response(method, StatusCode::OK, &val, request_id))
        }
        UpdateOutcome::NotFound => Some(v4_not_found(method, "Memory not found", path, request_id)),
        UpdateOutcome::BadRequest(detail) => {
            Some(v4_bad_request(method, &detail, path, request_id))
        }
        UpdateOutcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "memory_storage_unavailable",
            "The memory store could not be updated",
            path,
            request_id,
        )),
        UpdateOutcome::RevisionConflict => Some(memory_revision_conflict(method, path, request_id)),
        UpdateOutcome::IoError(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

async fn handle_delete_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    memory_id: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let id_clean =
        match validate_memory_id_strict(&Value::String(memory_id.to_owned()), "memory_id") {
            Ok(id) => id,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);

    enum DeleteOutcome {
        Deleted,
        NotFound,
        BadRequest(String),
        Fallback,
        RevisionConflict,
    }

    let outcome = tokio::task::spawn_blocking(move || {
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        match locate_flat_memory(&data_dir, &project_path, &id_clean) {
            LocatedMemory::Flat {
                filepath, scope, revision, ..
            } => {
                if !flat_memory_revision_is_current(&filepath, &revision) {
                    return DeleteOutcome::RevisionConflict;
                }
                if std::fs::remove_file(&filepath).is_err() {
                    return DeleteOutcome::NotFound;
                }
                if let Some(parent) = filepath.parent() {
                    invalidate_memory_listing_snapshot(&data_dir, parent, scope);
                }
                DeleteOutcome::Deleted
            }
            LocatedMemory::Package { .. } => {
                DeleteOutcome::BadRequest(package_guard_message(&id_clean, "delete"))
            }
            LocatedMemory::NotFound => DeleteOutcome::NotFound,
            LocatedMemory::Fallback => DeleteOutcome::Fallback,
            LocatedMemory::RevisionConflict => DeleteOutcome::RevisionConflict,
        }
    })
    .await
    .ok()?;

    match outcome {
        DeleteOutcome::Deleted => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"deleted": true}),
            request_id,
        )),
        DeleteOutcome::NotFound => Some(v4_not_found(method, "Memory not found", path, request_id)),
        DeleteOutcome::RevisionConflict => Some(memory_revision_conflict(method, path, request_id)),
        DeleteOutcome::BadRequest(detail) => {
            Some(v4_bad_request(method, &detail, path, request_id))
        }
        DeleteOutcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "memory_storage_unavailable",
            "The memory store could not be deleted",
            path,
            request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_toggle_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    memory_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["enabled"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let id_clean =
        match validate_memory_id_strict(&Value::String(memory_id.to_owned()), "memory_id") {
            Ok(id) => id,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
    let explicit_enabled: Option<bool> = match parsed.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "enabled must be a boolean or null",
                path,
                request_id,
            ));
        }
    };

    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    enum ToggleOutcome {
        Ok(Value),
        NotFound,
        PackageUnavailable,
        Fallback,
        RevisionConflict,
        IoError(String),
    }

    let outcome = tokio::task::spawn_blocking(move || {
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        let owner_package = skills::owner_global_skills_dir(&data_dir, owner_user_id).join(&id_clean);
        let located = if owner_package.join("SKILL.md").is_file() {
            LocatedMemory::Package {
                directory: owner_package,
                scope: "global",
            }
        } else {
            locate_flat_memory(&data_dir, &project_path, &id_clean)
        };
        let (filepath, scope, mut target, retained_frontmatter, revision) = match located {
            LocatedMemory::Flat {
                filepath,
                scope,
                record,
                retained_frontmatter,
                revision,
            } => (filepath, scope, record, retained_frontmatter, revision),
            LocatedMemory::Package { directory, scope } => {
                return match skills::toggle_memory_skill_package(
                    &data_dir,
                    &project_path,
                    &directory,
                    scope,
                    &id_clean,
                    owner_user_id,
                    explicit_enabled,
                ) {
                    Ok(updated) => {
                        if let Some(parent) = directory.parent() {
                            invalidate_memory_listing_snapshot(&data_dir, parent, scope);
                        }
                        ToggleOutcome::Ok(updated)
                    }
                    Err(SkillToggleError::NotFound) => ToggleOutcome::NotFound,
                    Err(SkillToggleError::Unavailable) => ToggleOutcome::PackageUnavailable,
                    Err(SkillToggleError::Io(error)) => ToggleOutcome::IoError(error.to_string()),
                };
            }
            LocatedMemory::Fallback => return ToggleOutcome::Fallback,
            LocatedMemory::NotFound => return ToggleOutcome::NotFound,
            LocatedMemory::RevisionConflict => return ToggleOutcome::RevisionConflict,
        };
        let cur_enabled = target
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let next_enabled = explicit_enabled.unwrap_or(!cur_enabled);
        target.insert("enabled".to_owned(), Value::Bool(next_enabled));
        let (md, stamp) = serialize_memory_markdown(&target, Some(&retained_frontmatter));
        target.insert("updated".to_owned(), Value::String(stamp));
        match replace_flat_memory_if_current(&filepath, &revision, &md) {
            Ok(true) => {}
            Ok(false) => return ToggleOutcome::RevisionConflict,
            Err(err) => return ToggleOutcome::IoError(err.to_string()),
        }
        if let Some(parent) = filepath.parent() {
            invalidate_memory_listing_snapshot(&data_dir, parent, scope);
        }
        ToggleOutcome::Ok(Value::Object(target))
    })
    .await
    .ok()?;

    match outcome {
        ToggleOutcome::Ok(val) => Some(v4_json_response(method, StatusCode::OK, &val, request_id)),
        ToggleOutcome::NotFound => Some(v4_not_found(method, "Memory not found", path, request_id)),
        ToggleOutcome::PackageUnavailable => Some(crate::routes::v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "memory_package_toggle_unavailable",
            "Installed skill package configuration cannot be toggled",
            path,
            request_id,
        )),
        ToggleOutcome::Fallback => Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "memory_package_toggle_unavailable",
            "Installed package memories cannot be toggled from this surface",
            path,
            request_id,
        )),
        ToggleOutcome::RevisionConflict => Some(memory_revision_conflict(method, path, request_id)),
        ToggleOutcome::IoError(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_merge_memories(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    peer_ip: Option<IpAddr>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let ctx = principal?;
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        true,
        Some(&["memory_ids", "name", "description", "body", "tags", "scope"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    let raw_ids = parsed
        .get("memory_ids")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let memory_ids = match normalize_merge_memory_ids(&raw_ids) {
        Ok(ids) => ids,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let name_val = parsed
        .get("name")
        .cloned()
        .unwrap_or_else(|| Value::String("Merged Memory".to_owned()));
    let desc_val = parsed
        .get("description")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let body_val = parsed
        .get("body")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let tags_val = parsed.get("tags").cloned().unwrap_or(Value::Null);
    let scope_val = parsed
        .get("scope")
        .cloned()
        .unwrap_or_else(|| Value::String("project".to_owned()));

    let name = match bounded_text(&name_val, "name", MEMORY_NAME_MAX_CHARS, false, true) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let description = match bounded_text(
        &desc_val,
        "description",
        MEMORY_DESCRIPTION_MAX_CHARS,
        true,
        true,
    ) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let body_text = match bounded_text(&body_val, "body", MEMORY_BODY_MAX_CHARS, true, false) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let explicit_tags = match normalize_memory_tags(&tags_val, true, "tags") {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let scope = match scope_val.as_str() {
        Some(s @ ("global" | "project")) => s.to_owned(),
        _ => {
            return Some(v4_bad_request(
                method,
                "scope must be 'global' or 'project'",
                path,
                request_id,
            ));
        }
    };
    let prov = build_write_provenance(headers, query, peer_ip, ctx, owner_id);
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);

    enum MergeOutcome {
        Merged(Value),
        BadRequest(String),
        SourceUnavailable(String),
        PolicyConflict(String),
        IoError(String),
    }

    let outcome = tokio::task::spawn_blocking(move || {
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        if has_pending_legacy_migration(&data_dir, &project_path) {
            return MergeOutcome::SourceUnavailable(
                "Memory sources require legacy storage migration".to_owned(),
            );
        }
        let mut sources = Vec::with_capacity(memory_ids.len());
        let mut missing = Vec::new();
        let mut unavailable = Vec::new();
        let mut package = None;
        let mut merged_frontmatter = BTreeMap::new();
        let mut policy_conflicts = BTreeSet::new();
        let mut sensitive = false;
        for sid in &memory_ids {
            match locate_flat_memory_on_disk(
                &data_dir,
                &project_path,
                sid,
                FlatMemoryLookup::MergeSource,
            ) {
                LocatedMemory::Flat {
                    filepath,
                    scope,
                    record,
                    mut retained_frontmatter,
                    revision,
                } => {
                    sensitive |= record.get("sensitive").and_then(Value::as_bool) == Some(true);
                    for key in ["requires_bins", "requires_env"] {
                        if let Some(value) = record.get(key).filter(|v| json_is_truthy(Some(v))) {
                            retained_frontmatter.insert(key.to_owned(), value.clone());
                        }
                    }
                    if merged_frontmatter.is_empty() {
                        merged_frontmatter = retained_frontmatter;
                    } else if !retained_frontmatter.is_empty() {
                        policy_conflicts.extend(
                            merged_frontmatter
                                .keys()
                                .chain(retained_frontmatter.keys())
                                .filter(|key| {
                                    merged_frontmatter.get(*key) != retained_frontmatter.get(*key)
                                })
                                .cloned(),
                        );
                    }
                    sources.push(FlatMemoryMergeSource {
                        id: sid.clone(),
                        path: filepath,
                        scope,
                        record,
                        revision,
                    });
                }
                LocatedMemory::Package { .. } => {
                    package.get_or_insert(sid.as_str());
                }
                LocatedMemory::NotFound => missing.push(sid.as_str()),
                LocatedMemory::Fallback | LocatedMemory::RevisionConflict => {
                    unavailable.push(sid.as_str());
                }
            }
        }
        if !unavailable.is_empty() {
            return MergeOutcome::SourceUnavailable(format!(
                "Cannot read merge sources: {}",
                unavailable.join(", ")
            ));
        }
        if !missing.is_empty() {
            return MergeOutcome::BadRequest(format!("Memories not found: {}", missing.join(", ")));
        }
        if let Some(id) = package {
            return MergeOutcome::BadRequest(package_guard_message(id, "merge"));
        }
        if !policy_conflicts.is_empty() {
            return MergeOutcome::PolicyConflict(format!(
                "Merge sources disagree on: {}",
                policy_conflicts.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        let merged_tags = match explicit_tags {
            Some(t) => t,
            None => {
                let mut seen: HashSet<String> = HashSet::new();
                let mut unioned: Vec<String> = Vec::new();
                for source in &sources {
                    for tag in coerce_str_list(source.record.get("tags")) {
                        let cleaned = tag.trim();
                        if cleaned.is_empty()
                            || cleaned.contains(',')
                            || cleaned.contains('\n')
                            || cleaned.contains('\r')
                            || cleaned.chars().count() > MEMORY_TAG_MAX_CHARS
                        {
                            continue;
                        }
                        if seen.insert(cleaned.to_owned()) {
                            unioned.push(cleaned.to_owned());
                            if unioned.len() >= MEMORY_TAG_MAX_ITEMS {
                                break;
                            }
                        }
                    }
                    if unioned.len() >= MEMORY_TAG_MAX_ITEMS {
                        break;
                    }
                }
                unioned
            }
        };
        let mut merged = match prepare_new_memory_record(
            name,
            description,
            body_text,
            merged_tags,
            scope.clone(),
            prov,
        ) {
            Ok(rec) => rec,
            Err(detail) => return MergeOutcome::BadRequest(detail),
        };
        let dirpath = target_memory_dir(&data_dir, &project_path, &scope);
        if let Err(err) = std::fs::create_dir_all(&dirpath) {
            return MergeOutcome::IoError(err.to_string());
        }
        let base_id = merged
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("merged_memory")
            .to_owned();
        merged.insert("sensitive".to_owned(), Value::Bool(sensitive));
        let has_merge_policy = !merged_frontmatter.is_empty();
        for key in ["requires_bins", "requires_env"] {
            if let Some(value) = merged_frontmatter.remove(key) {
                merged.insert(key.to_owned(), value);
            }
        }
        let (md, stamp) = serialize_memory_markdown(&merged, Some(&merged_frontmatter));
        let (final_id, merged_path) = match publish_new_memory_file(&dirpath, &base_id, &md) {
            Ok(result) => result,
            Err(err) => return MergeOutcome::IoError(err.to_string()),
        };
        merged.insert("id".to_owned(), Value::String(final_id));
        merged.insert("updated".to_owned(), Value::String(stamp));
        if has_merge_policy {
            if let FlatFileOutcome::Ok { record: Value::Object(projected), .. } =
                project_flat_memory_file(&md, &merged_path, &scope, false, false)
            {
                for key in [
                    "allow_implicit_invocation", "requires_tools", "requires_any_bins", "requires_os",
                    "homepage", "primary_env", "install_specs", "always", "eligible",
                    "ineligible_reasons",
                ] {
                    if let Some(value) = projected.get(key) {
                        merged.insert(key.to_owned(), value.clone());
                    }
                }
            }
        }
        invalidate_memory_listing_snapshot(&data_dir, &dirpath, &scope);

        let mut deleted_ids: Vec<String> = Vec::new();
        let mut failed_ids: Vec<String> = Vec::new();
        for source in sources {
            let removed = source.remove_if_current();
            if let Some(parent) = source.path.parent() {
                invalidate_memory_listing_snapshot(&data_dir, parent, source.scope);
            }
            if removed {
                deleted_ids.push(source.id);
            } else {
                failed_ids.push(source.id);
            }
        }
        MergeOutcome::Merged(json!({
            "merged_memory": Value::Object(merged),
            "deleted_ids": deleted_ids,
            "failed_ids": failed_ids,
        }))
    })
    .await
    .ok()?;

    match outcome {
        MergeOutcome::Merged(val) => Some(v4_json_response(
            method,
            StatusCode::CREATED,
            &val,
            request_id,
        )),
        MergeOutcome::BadRequest(detail) => Some(v4_bad_request(method, &detail, path, request_id)),
        MergeOutcome::SourceUnavailable(detail) => Some(crate::routes::v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "memory_merge_source_unavailable",
            &detail,
            path,
            request_id,
        )),
        MergeOutcome::PolicyConflict(detail) => Some(crate::routes::v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "memory_merge_policy_conflict",
            &detail,
            path,
            request_id,
        )),
        MergeOutcome::IoError(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_clear_memories(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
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
    let parsed = match parse_json_body(body, headers, false, true, Some(&["confirm"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if parsed.get("confirm") != Some(&Value::Bool(true)) {
        return Some(v4_bad_request(
            method,
            "confirm=true is required",
            path,
            request_id,
        ));
    }
    let data_dir = routes.data_dir();
    let project_path = resolve_project_path(routes, query);
    let result = tokio::task::spawn_blocking(move || {
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        let memories = scan_flat_memories(&data_dir, &project_path, "all", true, false)?;
        let total = memories.len();
        let global = memories
            .iter()
            .filter(|m| m.get("scope").and_then(Value::as_str) == Some("global"))
            .count();
        let project = memories
            .iter()
            .filter(|m| m.get("scope").and_then(Value::as_str) == Some("project"))
            .count();
        let mut deleted_ids: Vec<String> = Vec::new();
        let mut failed_ids: Vec<String> = Vec::new();
        for mem in memories {
            let mid = mem
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let scope = mem.get("scope").and_then(Value::as_str).unwrap_or("global");
            let filepath =
                target_memory_dir(&data_dir, &project_path, scope).join(format!("{mid}.md"));
            if std::fs::remove_file(&filepath).is_ok() {
                if let Some(parent) = filepath.parent() {
                    invalidate_memory_listing_snapshot(&data_dir, parent, scope);
                }
                deleted_ids.push(mid);
            } else {
                failed_ids.push(mid);
            }
        }
        Some(json!({
            "total": total,
            "global": global,
            "project": project,
            "deleted_ids": deleted_ids,
            "failed_ids": failed_ids,
        }))
    })
    .await
    .ok()??;

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_parser_matches_python_rules() {
        let md = "---\nname: Rust Route Test\ndescription: >\n  Line one\n  line two\nenabled: true\ntags: [rust, api]\nprovenance: {\"source_class\": \"owner_stated\"}\n---\n\nHello body.\n";
        let (meta, body) = parse_frontmatter(md).into_parts();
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
    fn nested_yaml_block_uses_native_package_metadata() {
        let md = "---\nname: Pkg\nmetadata:\n  openclaw:\n    always: true\n---\nBody\n";
        let (meta, body) = parse_frontmatter(md).into_parts();
        assert_eq!(meta.get("name"), Some(&json!("Pkg")));
        assert_eq!(meta["metadata"]["openclaw"]["always"], true);
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn working_facts_key_matches_python_sha256_tuple() {
        let k1 = working_facts_key(1, None, "conv-1");
        let k2 = working_facts_key(2, None, "conv-1");
        assert_eq!(k1.len(), 64);
        assert_ne!(k1, k2);
    }

    #[test]
    fn secret_scanner_matches_tofu_memory_redact_rules() {
        let mut fields = Map::new();
        fields.insert(
            "body".to_owned(),
            json!("line one\ntoken: sk-live-q9w8e7r6t5y4u3i2o1p0\nBearer abcdefgh123456"),
        );
        assert_eq!(
            secret_findings(&fields),
            vec!["body: token (line 2)", "body: bearer (line 3)"]
        );

        let mut safe = Map::new();
        safe.insert(
            "body".to_owned(),
            json!("max_tokens: 128000\nthe token budget is large\nplain lesson text"),
        );
        assert!(secret_findings(&safe).is_empty());
    }

    #[test]
    fn frontmatter_roundtrip_escapes_braces_in_json_fields() {
        let mut mem = Map::new();
        mem.insert("name".to_owned(), json!("Brace Demo"));
        mem.insert("description".to_owned(), json!("Checks JSON escaping"));
        mem.insert("enabled".to_owned(), json!(true));
        mem.insert("tags".to_owned(), json!(["rust", "memory"]));
        mem.insert("created".to_owned(), json!("2026-12-01T00:00:00Z"));
        mem.insert("body".to_owned(), json!("Body text"));
        mem.insert(
            "provenance".to_owned(),
            json!({"source_class": "owner_stated", "note": "a {b}"}),
        );
        let (md, _) = serialize_memory_markdown(&mem, None);
        assert!(md.contains(r"\u007bb\u007d"));
        let (meta, body) = parse_frontmatter(&md).into_parts();
        assert_eq!(meta["provenance"]["note"], json!("a {b}"));
        assert_eq!(body.trim(), "Body text");
    }

    #[test]
    fn merge_removes_only_sources_at_the_revision_it_read() {
        let dir = tempfile::tempdir().unwrap();
        let make_source = |name: &str| {
            let path = dir.path().join(format!("{name}.md"));
            std::fs::write(&path, "Original fixture.").unwrap();
            let (FlatFileOutcome::Ok { record: Value::Object(record), .. }, revision) =
                read_versioned_flat_memory_file(&path, "global").unwrap()
            else {
                panic!("valid fixture must project a memory record");
            };
            FlatMemoryMergeSource {
                id: name.into(),
                path,
                scope: "global",
                record,
                revision,
            }
        };

        let unchanged = make_source("unchanged");
        assert!(unchanged.remove_if_current());
        assert!(!unchanged.path.exists());

        let edited = make_source("edited");
        std::fs::write(&edited.path, "Newly edited fixture.").unwrap();
        assert!(!edited.remove_if_current());
        assert_eq!(
            std::fs::read_to_string(&edited.path).unwrap(),
            "Newly edited fixture."
        );

        let replaced = make_source("replaced");
        let replacement = dir.path().join("replacement.md");
        std::fs::write(&replacement, "Replacement fixture.").unwrap();
        std::fs::rename(replacement, &replaced.path).unwrap();
        assert!(!replaced.remove_if_current());
        assert_eq!(
            std::fs::read_to_string(&replaced.path).unwrap(),
            "Replacement fixture."
        );
    }

    #[cfg(unix)]
    #[test]
    fn merge_rejects_replacement_with_same_length_and_modification_time() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.md");
        let replacement = dir.path().join("replacement.md");
        std::fs::write(&source, "Original fixture.").unwrap();
        let (_, revision) = read_versioned_flat_memory_file(&source, "global").unwrap();
        std::fs::write(&replacement, "Replaced fixture.").unwrap();
        let file = File::options().write(true).open(&replacement).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(revision.modified().unwrap()))
            .unwrap();
        std::fs::rename(replacement, &source).unwrap();
        let current = std::fs::symlink_metadata(&source).unwrap();
        assert_eq!(current.len(), revision.len());
        assert_eq!(current.modified().unwrap(), revision.modified().unwrap());
        assert!(!memory_source_revision_matches(&revision, &current));
    }

    #[test]
    fn new_memory_does_not_overwrite_a_path_claimed_after_id_selection() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = allocate_memory_id(dir.path(), "fixture", 0);
        std::fs::write(&candidate.1, "First writer.").unwrap();
        let mut staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        staged.write_all(b"Second writer.").unwrap();
        staged.as_file().sync_all().unwrap();

        let (id, path) = persist_new_memory_file(dir.path(), "fixture", staged, candidate).unwrap();
        assert_eq!(id, "fixture_1");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("fixture.md")).unwrap(),
            "First writer."
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "Second writer.");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn flat_memory_write_preserves_concurrent_edit_and_cleans_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.md");
        std::fs::write(&path, "Source revision.").unwrap();
        let (_, revision) = read_versioned_flat_memory_file(&path, "global").unwrap();
        assert!(replace_flat_memory_if_current(&path, &revision, "Accepted edit.").unwrap());

        let (_, revision) = read_versioned_flat_memory_file(&path, "global").unwrap();
        let staged = stage_memory_write(dir.path(), "Stale API edit.", false).unwrap();
        std::fs::write(&path, "External replacement.").unwrap();
        assert!(!persist_flat_memory_if_current(&path, &revision, staged).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "External replacement.");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let occupied_directory = dir.path().join("directory");
        std::fs::create_dir(&occupied_directory).unwrap();
        assert!(write_text_file_atomic(&occupied_directory, "Unpublished edit.", false).is_err());
        assert!(occupied_directory.is_dir());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
