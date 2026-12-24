//! Native Rust handlers for flat experience-memory CRUD and storage-backed
//! conversation working-facts reads & mutations (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/routes` + `packages/tofu-memory/src/storage/`):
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
use tofu_contracts::working_facts_records::{self, RecordError, ScopedRecord};
use tofu_memory::working_facts::commands::{ProposalAuthor, ProposalError, RecordProposal};
use working_fact_sources::QuotedSources;

mod flat_crud;
mod merge_and_projection;
mod working_facts_handlers;

pub(crate) use flat_crud::fetch_front_embedding_if_configured;
#[cfg(test)]
use flat_crud::{allocate_memory_id, persist_new_memory_file};
use flat_crud::{
    handle_clear_memories, handle_create_memory, handle_delete_memory, handle_get_memory,
    handle_list_memories, handle_merge_memories, handle_preview_clear_memories,
    handle_promote_memory, handle_search_memories, handle_toggle_memory, handle_update_memory,
    make_memory_id,
};
pub(super) use merge_and_projection::memory_fs_mutex;
use merge_and_projection::{
    build_write_provenance, edited_provenance, flat_memory_revision_is_current, format_commas,
    invalidate_memory_listing_snapshot, json_is_truthy, locate_flat_memory,
    locate_flat_memory_on_disk, memory_revision_conflict, package_guard_message,
    prepare_new_memory_record, project_flat_memory_file, py_repr_str, read_flat_memory_file,
    replace_flat_memory_if_current, scan_flat_memories, serialize_memory_markdown,
    stage_memory_write, target_memory_dir, truncate_utf8, FlatFileOutcome, FlatMemoryLookup,
    FlatMemoryMergeSource, LocatedFlatMemory, LocatedMemory,
};
pub(crate) use merge_and_projection::{
    coerce_str_list, find_lesson_by_id, load_all_lesson_records, load_eligible_flat_memories,
    parse_frontmatter, project_memory_fields, py_title_case, secret_findings,
    secret_refusal_message, utc_iso_micros_now, value_as_py_str, write_text_file_atomic,
};
#[cfg(test)]
use merge_and_projection::{
    memory_source_revision_matches, persist_flat_memory_if_current, read_versioned_flat_memory_file,
};
pub(crate) use working_facts_handlers::project_review_facts;
#[cfg(test)]
use working_facts_handlers::working_facts_key;
use working_facts_handlers::{
    handle_read_working_fact_consumers, handle_read_working_facts, handle_update_working_facts,
};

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

const RESERVED_MEMORY_SEGMENTS: [&str; 3] = ["merge", "actions", "search"];

enum MemoryRoute {
    List,
    Search,
    Item(String),
    Toggle(String),
    Promote(String),
    Merge,
    ActionsClear,
    WorkingFacts(String),
    WorkingFactConsumers(String),
}

fn match_route(path: &str) -> Option<MemoryRoute> {
    if path == "/api/v4/memory" {
        return Some(MemoryRoute::List);
    }
    if path == "/api/v4/memory/search" {
        return Some(MemoryRoute::Search);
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
        if let Some(raw_id) = rest.strip_suffix("/promote") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                let decoded = percent_decode_segment(raw_id)?;
                if !RESERVED_MEMORY_SEGMENTS.contains(&decoded.as_str()) {
                    return Some(MemoryRoute::Promote(decoded));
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
            | (&Method::POST, Some(MemoryRoute::Promote(_)))
            | (&Method::POST, Some(MemoryRoute::Merge))
            | (&Method::POST, Some(MemoryRoute::ActionsClear))
            | (&Method::POST, Some(MemoryRoute::WorkingFacts(_)))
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
    peer_ip: Option<IpAddr>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, peer_ip, principal, request_id,
    ))
}

async fn handle_inner(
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
        MemoryRoute::Search => match *method {
            Method::GET | Method::HEAD => {
                handle_search_memories(routes, method, path, query, headers, principal, request_id)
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
        MemoryRoute::Promote(memory_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_promote_memory(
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

/// Mirror `packages/tofu-front-rs/host/src/routes/mod.rs` (up to 3 passes).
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

pub(crate) fn resolve_project_path_from(raw: Option<String>, fallback_root: PathBuf) -> PathBuf {
    if let Some(raw) = raw {
        let decoded = decode_proxy_path_arg(&raw);
        if !decoded.is_empty() {
            return PathBuf::from(decoded);
        }
    }
    fallback_root
}

pub(crate) fn resolve_project_path(routes: &NativeRoutes, query: Option<&str>) -> PathBuf {
    resolve_project_path_from(query_param(query, "project_path"), routes.project_root())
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
    fn flat_frontmatter_keeps_body_spacing_and_omits_empty_tags() {
        let md = "---\r\ntags: [one, '', two]\r\n---\r\n\r\n  # Title\r\n";
        let (meta, body) = parse_frontmatter(md).into_parts();
        assert_eq!(meta["tags"], json!(["one", "two"]));
        assert_eq!(body, "\r\n  # Title\r\n");
    }

    #[test]
    fn flat_memory_uses_legacy_requirements_before_package_defaults() {
        let md = concat!(
            "---\nrequires_env: [TOFU_TEST_ABSENT_FLAT_MEMORY_VAR]\n",
            "metadata:\n  openclaw:\n    requires:\n      env: [PATH]\n---\nbody"
        );
        let FlatFileOutcome::Ok { record, .. } =
            project_flat_memory_file(md, Path::new("env_test.md"), "global", false, false)
        else {
            panic!("expected flat memory")
        };
        assert_eq!(
            record["requires_env"],
            json!(["TOFU_TEST_ABSENT_FLAT_MEMORY_VAR"])
        );
        assert_eq!(record["eligible"], false);
        assert!(record.get("body").is_none());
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
            let (
                FlatFileOutcome::Ok {
                    record: Value::Object(record),
                    ..
                },
                revision,
            ) = read_versioned_flat_memory_file(&path, "global").unwrap()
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
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "External replacement."
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let occupied_directory = dir.path().join("directory");
        std::fs::create_dir(&occupied_directory).unwrap();
        assert!(write_text_file_atomic(&occupied_directory, "Unpublished edit.", false).is_err());
        assert!(occupied_directory.is_dir());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
