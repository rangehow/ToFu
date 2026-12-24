//! Unified Hybrid Memory & Context Governance Engine (`tofu-harness-index` + `owner_memory_v1`).
//!
//! # Architecture
//!
//! 1. **Single Authority (`owner_memory_v1`) + Legacy `.md` Auto-Import**:
//!    Merges storage-backed `owner_memory_v1` records with legacy flat markdown
//!    memories (`<data_root>/memories/global/*.md` and `<workspace>/.tofu/memories/*.md`),
//!    auto-importing unmigrated disk files once per `(data_root, workspace, owner)` via
//!    idempotent `record.put` so CLI tools, Web UI, and engine turns share one truth.
//! 2. **Hybrid Retrieval (Okapi BM25 + HNSW Vector ANN + RRF + TemporalBoost)**:
//!    Indexes active memories in `tofu_harness_index::HybridIndex::cosine` with
//!    CJK-bigram + technical identifier (`camelCase` / `snake_case`) tokenization.
//!    When an OpenAI-compatible embedding endpoint is configured in `server_config.json`,
//!    dense vectors are persisted alongside memories and fused via RRF; when unconfigured
//!    or unreachable, search degrades cleanly to pure BM25 + 30-day `TemporalBoost`.
//! 3. **Mem0 Dedup + 3x Recurrence Graduation + Zep Bi-Temporal Lifecycle**:
//!    Write consolidation merges near-duplicate active memories (Jaccard >= 0.72 or
//!    normalized title match), increments `recurrence_count`, and emits a
//!    `graduation_proposal` once a lesson recurs >= 3 times (promoting recurring lessons
//!    into durable `SKILL.md` / `AGENTS.md` / My Context rules). Explicit `supersedes_id`
//!    marks the prior record `status = "superseded"` with `invalidated_at_ms` &
//!    `superseded_by` while stamping `valid_from_ms` on the new fact.
//! 4. **Zero KV-Prefix-Breaking 2-Layer Context Injection**:
//!    - **Layer 1 (Static Session Prefix)**: `My Context` + project `AGENTS.md`/`CLAUDE.md`
//!      + enabled `skills_index` (name + description only). Static across turns.
//!    - **Layer 4 Tail (`Role::User`, `is_meta = true`)**: On-demand hybrid top-K active
//!      memories for the current turn + full `SKILL.md` body expansion whenever the user
//!      explicitly references `$skill-id`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_contracts::storage_protocol::normalize_hybrid_index_query;
use tofu_harness_index::{
    tokenize, HybridDoc, HybridIndex, HybridQuery, HybridReadCache, IndexScope, MemKv,
    TemporalBoost,
};
use tofu_storage_client::StorageV2Client;

use crate::engine::cancel::CancelToken;
use crate::engine::provider_wire::{
    model_transport_for_data_root, HttpStreamingTransport, StreamingTransportPort,
};
use crate::engine::tools::MEMORY_NAMESPACE;
use crate::wire::SealedRequest;

/// Recency decay half-life (30 days) for hybrid memory retrieval.
pub const MEMORY_TEMPORAL_HALF_LIFE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Maximum recency multiplier boost (+25% for brand-new memories).
pub const MEMORY_TEMPORAL_BOOST_WEIGHT: f64 = 0.25;
/// Token-set Jaccard threshold for Mem0 write-time deduplication.
pub const MEM0_DEDUP_JACCARD_THRESHOLD: f64 = 0.72;
/// Recurrence count at which a lesson proposes graduation to a Skill or Rule.
pub const MEMORY_GRADUATION_RECURRENCE_THRESHOLD: u64 = 3;

const TAIL_MEMORY_TOP_K: usize = 6;
/// Structural section count rendered inline for multi-section skills before
/// emitting an explicit `read_file` overflow pointer for remaining sections.
const SKILL_INLINE_SECTION_COUNT: usize = 3;

/// Result of a hybrid memory search hit.
#[derive(Debug, Clone)]
pub struct HybridMemoryHit {
    pub memory: Value,
    pub score: f64,
    pub bm25_score: Option<f64>,
    pub vector_score: Option<f32>,
    pub matched_terms: Vec<String>,
}

/// Optional OpenAI-compatible embedding provider configuration from `server_config.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingEndpointConfig {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
}

/// Write consolidation decision returned by [`consolidate_memory_write`].
#[derive(Debug, Clone)]
pub struct ConsolidatedMemoryWrite {
    pub action: &'static str,
    pub memory_id: String,
    pub record: Value,
    pub expected_version: u64,
    pub merged_from_existing: bool,
    pub recurrence_count: u64,
    pub graduation_proposal: Option<String>,
    pub superseded_update: Option<(String, u64, Value)>,
}

/// Inputs for [`consolidate_memory_write`].
#[derive(Debug, Clone)]
pub struct MemoryWriteInput<'a> {
    pub owner_user_id: u64,
    pub requested_id: Option<&'a str>,
    pub generated_id: &'a str,
    pub name: &'a str,
    pub description: &'a str,
    pub body: &'a str,
    pub tags: Vec<String>,
    pub scope: &'a str,
    pub supersedes_id: Option<&'a str>,
    pub embedding: Option<Vec<f32>>,
    pub now_ms: u64,
}

fn now_unix_ms() -> u64 {
    tofu_bytes_util::now_unix_ms_u64()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

use tofu_bytes_util::sha256_hex;

/// Matches `packages/tofu-front-rs/host/src/routes/user_context.rs::sanitize_scope`.
fn sanitize_profile_scope(scope: &str) -> String {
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

fn extract_string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn extract_embedding(value: Option<&Value>) -> Option<Vec<f32>> {
    let arr = value?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let f = item.as_f64()? as f32;
        if !f.is_finite() {
            return None;
        }
        out.push(f);
    }
    Some(out)
}

/// Returns `true` when a memory record is active and eligible for retrieval.
pub fn is_memory_active(record: &Value, now_ms: u64) -> bool {
    if record.get("enabled").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if let Some(status) = record.get("status").and_then(Value::as_str) {
        if matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "superseded" | "disproved" | "archived" | "deleted" | "inactive"
        ) {
            return false;
        }
    }
    if let Some(invalidated) = record.get("invalidated_at_ms").and_then(Value::as_u64) {
        if invalidated > 0 && invalidated <= now_ms {
            return false;
        }
    }
    true
}

// ── Markdown Frontmatter Parser (Legacy Memories & SKILL.md) ─────────────────

#[derive(Debug, Clone, Default)]
struct ParsedFrontmatter {
    fields: HashMap<String, String>,
    tags: Vec<String>,
    list_fields: HashMap<String, Vec<String>>,
    body: String,
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_owned()
    } else {
        s.to_owned()
    }
}

fn is_yaml_list_frontmatter_key(key: &str) -> bool {
    matches!(
        key,
        "tags" | "triggers" | "keywords" | "paths" | "globs" | "file_patterns" | "related_paths"
    )
}

fn parse_markdown_frontmatter(raw: &str) -> ParsedFrontmatter {
    let normalized = raw.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return ParsedFrontmatter {
            fields: HashMap::new(),
            tags: Vec::new(),
            list_fields: HashMap::new(),
            body: normalized.trim().to_owned(),
        };
    };
    let Some(end_idx) = rest.find("\n---\n").or_else(|| {
        if rest.ends_with("\n---") {
            Some(rest.len().saturating_sub(4))
        } else {
            None
        }
    }) else {
        return ParsedFrontmatter {
            fields: HashMap::new(),
            tags: Vec::new(),
            list_fields: HashMap::new(),
            body: normalized.trim().to_owned(),
        };
    };
    let header = &rest[..end_idx];
    let body_start = (end_idx + 5).min(rest.len());
    let body = rest[body_start..].trim().to_owned();

    let mut fields = HashMap::new();
    let mut list_fields: HashMap<String, Vec<String>> = HashMap::new();
    let mut active_list_key: Option<String> = None;

    for line in header.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(ref list_key) = active_list_key {
            if let Some(item) = trimmed.strip_prefix("- ") {
                let entry = unquote_yaml_scalar(item);
                if !entry.is_empty() {
                    list_fields.entry(list_key.clone()).or_default().push(entry);
                }
                continue;
            }
            active_list_key = None;
        }
        if let Some((key_raw, val_raw)) = line.split_once(':') {
            let key = key_raw.trim().to_ascii_lowercase();
            let val = val_raw.trim();
            if is_yaml_list_frontmatter_key(&key) {
                if val.is_empty() {
                    active_list_key = Some(key);
                } else {
                    let inner = if val.starts_with('[') && val.ends_with(']') && val.len() >= 2 {
                        &val[1..val.len() - 1]
                    } else {
                        val
                    };
                    let entries = list_fields.entry(key).or_default();
                    for part in inner.split(',') {
                        let item = unquote_yaml_scalar(part);
                        if !item.is_empty() {
                            entries.push(item);
                        }
                    }
                }
            } else {
                fields.insert(key, unquote_yaml_scalar(val));
            }
        }
    }

    let tags = list_fields.get("tags").cloned().unwrap_or_default();
    ParsedFrontmatter {
        fields,
        tags,
        list_fields,
        body,
    }
}

/// Parses a legacy flat markdown memory file (`<id>.md`) into an `owner_memory_v1` JSON record.
pub fn parse_flat_memory_markdown(
    id: &str,
    scope: &str,
    owner_user_id: u64,
    raw: &str,
    fallback_ts_ms: u64,
) -> Option<Value> {
    let parsed = parse_markdown_frontmatter(raw);
    let name = parsed
        .fields
        .get("name")
        .or_else(|| parsed.fields.get("title"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.to_owned());
    let description = parsed
        .fields
        .get("description")
        .cloned()
        .unwrap_or_default();
    if name.is_empty() && parsed.body.is_empty() {
        return None;
    }
    let enabled = parsed
        .fields
        .get("enabled")
        .map(|s| !matches!(s.to_ascii_lowercase().as_str(), "false" | "0" | "no"))
        .unwrap_or(true);
    let status = parsed
        .fields
        .get("status")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "active".to_owned());
    let recurrence_count = parsed
        .fields
        .get("recurrence_count")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);
    let valid_from_ms = parsed
        .fields
        .get("valid_from_ms")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(fallback_ts_ms);
    let mut obj = Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("owner_user_id".into(), json!(owner_user_id));
    obj.insert("name".into(), json!(name));
    obj.insert("description".into(), json!(description));
    obj.insert("body".into(), json!(parsed.body));
    obj.insert("tags".into(), json!(parsed.tags));
    obj.insert("scope".into(), json!(scope));
    obj.insert("enabled".into(), json!(enabled));
    obj.insert("status".into(), json!(status));
    obj.insert("recurrence_count".into(), json!(recurrence_count));
    obj.insert("valid_from_ms".into(), json!(valid_from_ms));
    obj.insert("created_at_ms".into(), json!(fallback_ts_ms));
    obj.insert("updated_at_ms".into(), json!(fallback_ts_ms));
    obj.insert("imported_from_flat_md".into(), json!(true));
    if let Some(inv) = parsed
        .fields
        .get("invalidated_at_ms")
        .and_then(|s| s.parse::<u64>().ok())
    {
        obj.insert("invalidated_at_ms".into(), json!(inv));
    }
    if let Some(sup) = parsed.fields.get("superseded_by").filter(|s| !s.is_empty()) {
        obj.insert("superseded_by".into(), json!(sup));
    }
    Some(Value::Object(obj))
}

fn scan_disk_memories(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
) -> Vec<Value> {
    let mut dirs: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Some(root) = data_root {
        dirs.push((root.join("memories").join("global"), "global"));
    }
    if let Some(ws) = workspace {
        dirs.push((ws.join(".tofu").join("memories"), "project"));
    }
    let mut out = Vec::new();
    for (dir, scope) in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.starts_with('.') {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mtime_ms = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or_else(now_unix_ms);
            if let Some(rec) =
                parse_flat_memory_markdown(stem, scope, owner_user_id, &raw, mtime_ms)
            {
                out.push(rec);
            }
        }
    }
    out
}

fn imported_roots_cache() -> &'static Mutex<HashSet<(String, String, u64)>> {
    static CACHE: OnceLock<Mutex<HashSet<(String, String, u64)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

fn project_memory_record_value(
    item: &tofu_memory::project_memory::ProjectMemoryItem,
    owner_user_id: u64,
    project_uid: &str,
    stale_paths: Vec<String>,
    fallback_now: u64,
) -> (u64, Value) {
    let updated_ms = parse_iso_to_ms(&item.updated_at).unwrap_or(fallback_now);
    let created_ms = parse_iso_to_ms(&item.created_at).unwrap_or(updated_ms);
    let file_path = format!(".tofu/memory/{}", item.relative_file_path());
    let rec = json!({
        "id": item.id,
        "owner_user_id": owner_user_id,
        "name": item.title,
        "description": item.summary,
        "body": item.body,
        "tags": item.tags,
        "scope": "project",
        "project_uid": project_uid,
        "kind": item.kind.as_str(),
        "trust": item.trust.as_str(),
        "review_state": item.review_state.as_str(),
        "owner_locked": item.owner_locked,
        "related_paths": item.related_paths,
        "stale_anchors": stale_paths,
        "file_path": file_path,
        "enabled": true,
        "status": item.status.as_str(),
        "revision": item.revision,
        "recurrence_count": item.recurrence_count,
        "valid_from_ms": created_ms,
        "created_at_ms": created_ms,
        "updated_at_ms": updated_ms,
        "repo_native": true,
    });
    (item.revision, rec)
}

#[derive(Clone)]
struct CachedCardEntry {
    stamp: FileStamp,
    recorded_at_sec: i64,
    item: tofu_memory::project_memory::ProjectMemoryItem,
    search_record: (u64, Value),
}

#[derive(Clone)]
struct CachedProjectMemoryCards {
    manifest_stamp: FileStamp,
    project_uid: String,
    cards_by_path: HashMap<PathBuf, CachedCardEntry>,
    active_items_by_id: HashMap<String, tofu_memory::project_memory::ProjectMemoryItem>,
    records_without_staleness: Vec<(u64, Value)>,
}

fn load_cached_project_memory_cards(
    workspace: &Path,
    owner_user_id: u64,
) -> Arc<CachedProjectMemoryCards> {
    let store = tofu_memory::project_memory::ProjectMemoryStore::new(workspace);
    let memory_dir = workspace.join(".tofu").join("memory");
    let manifest_path = memory_dir.join("manifest.json");
    let mut manifest_stamp = FileStamp::of(&manifest_path);
    if !manifest_stamp.exists && workspace.join(".tofu/memories").is_dir() {
        let _ = store.adopt_legacy_flat_memories();
        manifest_stamp = FileStamp::of(&manifest_path);
    }
    let key = (workspace.to_path_buf(), owner_user_id);
    let prev = project_memory_records_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    let project_uid = match prev.as_ref() {
        Some(p) if p.manifest_stamp == manifest_stamp && manifest_stamp.exists => {
            p.project_uid.clone()
        }
        _ => store
            .read_manifest()
            .ok()
            .flatten()
            .map(|m| m.project_uid)
            .unwrap_or_default(),
    };

    let mut current_files: Vec<(
        tofu_memory::project_memory::MemoryKind,
        String,
        PathBuf,
        FileStamp,
    )> = Vec::new();
    for kind in tofu_memory::project_memory::MemoryKind::all() {
        let subdir = memory_dir.join(kind.subdir());
        let Ok(entries) = std::fs::read_dir(&subdir) else {
            continue;
        };
        let mut kind_paths: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        kind_paths.sort();
        for path in kind_paths {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.starts_with('.') {
                continue;
            }
            let stamp = FileStamp::of(&path);
            current_files.push((kind, stem.to_owned(), path, stamp));
        }
    }

    let prev_uid_matches = prev.as_ref().is_some_and(|p| p.project_uid == project_uid);
    if prev_uid_matches {
        if let Some(ref prev_arc) = prev {
            if prev_arc.cards_by_path.len() == current_files.len()
                && current_files.iter().all(|(_, _, path, stamp)| {
                    prev_arc.cards_by_path.get(path).is_some_and(|entry| {
                        entry.stamp == *stamp && entry.stamp.mtime_sec < entry.recorded_at_sec
                    })
                })
            {
                return Arc::clone(prev_arc);
            }
        }
    }

    let fallback_now = now_unix_ms();
    let now_sec = (fallback_now / 1000) as i64;
    let mut cards_by_path = HashMap::with_capacity(current_files.len());
    let mut active_entries: Vec<(tofu_memory::project_memory::ProjectMemoryItem, (u64, Value))> =
        Vec::with_capacity(current_files.len());

    for (kind, stem, path, stamp) in current_files {
        let reused = if prev_uid_matches {
            prev.as_ref()
                .and_then(|p| p.cards_by_path.get(&path))
                .filter(|entry| {
                    entry.stamp == stamp && entry.stamp.mtime_sec < entry.recorded_at_sec
                })
                .cloned()
        } else {
            None
        };
        let entry = if let Some(cached) = reused {
            cached
        } else {
            let Some(item) = store.read_active_card_file(kind, &stem, &path) else {
                continue;
            };
            let search_record = project_memory_record_value(
                &item,
                owner_user_id,
                &project_uid,
                Vec::new(),
                fallback_now,
            );
            CachedCardEntry {
                stamp,
                recorded_at_sec: now_sec,
                item,
                search_record,
            }
        };
        if entry.item.is_active() {
            active_entries.push((entry.item.clone(), entry.search_record.clone()));
        }
        cards_by_path.insert(path, entry);
    }

    active_entries.sort_by(|(a, _), (b, _)| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.trust.cmp(&b.trust))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut active_items_by_id = HashMap::with_capacity(active_entries.len());
    let mut records_without_staleness = Vec::with_capacity(active_entries.len());
    for (item, rec) in active_entries {
        active_items_by_id.insert(item.id.clone(), item);
        records_without_staleness.push(rec);
    }

    let built = Arc::new(CachedProjectMemoryCards {
        manifest_stamp,
        project_uid,
        cards_by_path,
        active_items_by_id,
        records_without_staleness,
    });
    project_memory_records_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::clone(&built));
    built
}

/// Load live active project memories directly from `.tofu/memory/` using an
/// incremental per-card `FileStamp` cache WITHOUT hashing every anchored repo
/// file up front. Callers that display matched hits hydrate `stale_anchors`
/// lazily on the final top-K hits via [`hydrate_project_memory_hit_staleness`].
pub fn load_project_memory_records_fast(workspace: &Path, owner_user_id: u64) -> Vec<(u64, Value)> {
    load_cached_project_memory_cards(workspace, owner_user_id)
        .records_without_staleness
        .clone()
}

/// Hydrate `stale_anchors` lazily ONLY for matched repo-native project memory
/// hits using a single batch exact-stamp digest cache, reusing `preloaded_cards`
/// when already loaded by the caller.
fn hydrate_project_memory_hit_staleness_with_cards(
    workspace: &Path,
    owner_user_id: u64,
    preloaded_cards: Option<&CachedProjectMemoryCards>,
    hits: &mut [HybridMemoryHit],
) {
    if hits.is_empty() {
        return;
    }
    let loaded_owned;
    let cached: &CachedProjectMemoryCards = match preloaded_cards {
        Some(c) => c,
        None => {
            loaded_owned = load_cached_project_memory_cards(workspace, owner_user_id);
            &loaded_owned
        }
    };
    let mut matched_items = Vec::new();
    let mut seen = HashSet::new();
    for hit in hits.iter() {
        if hit.memory.get("repo_native").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(id) = hit.memory.get("id").and_then(Value::as_str) else {
            continue;
        };
        if seen.insert(id.to_owned()) {
            if let Some(item) = cached.active_items_by_id.get(id) {
                matched_items.push(item.clone());
            }
        }
    }
    if matched_items.is_empty() {
        return;
    }
    let store = tofu_memory::project_memory::ProjectMemoryStore::new(workspace);
    let stale_by_id = store.check_items_staleness_source_only(&matched_items);
    for hit in hits.iter_mut() {
        if hit.memory.get("repo_native").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(id) = hit
            .memory
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let stale_paths: Vec<String> = stale_by_id
            .get(&id)
            .map(|list| {
                list.iter()
                    .map(|s| format!("{} ({})", s.path, s.reason))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(obj) = hit.memory.as_object_mut() {
            obj.insert("stale_anchors".into(), json!(stale_paths));
        }
    }
}

/// Load live active project memories directly from `.tofu/memory/` (single authority)
/// using the incremental per-card `FileStamp` cache plus batch exact-stamp staleness
/// checks. Automatically adopts legacy `.tofu/memories/*.md` once when present.
pub fn load_project_memory_records(workspace: &Path, owner_user_id: u64) -> Vec<(u64, Value)> {
    let cached = load_cached_project_memory_cards(workspace, owner_user_id);
    if cached.records_without_staleness.is_empty() {
        return Vec::new();
    }
    let store = tofu_memory::project_memory::ProjectMemoryStore::new(workspace);
    let items: Vec<tofu_memory::project_memory::ProjectMemoryItem> = cached
        .records_without_staleness
        .iter()
        .filter_map(|(_, val)| {
            val.get("id")
                .and_then(Value::as_str)
                .and_then(|id| cached.active_items_by_id.get(id))
                .cloned()
        })
        .collect();
    let stale_by_id = store.check_items_staleness(&items);
    cached
        .records_without_staleness
        .iter()
        .map(|(rev, rec)| {
            let mut cloned = rec.clone();
            if let Some(id) = rec.get("id").and_then(Value::as_str) {
                if let Some(stale) = stale_by_id.get(id) {
                    let stale_paths: Vec<String> = stale
                        .iter()
                        .map(|s| format!("{} ({})", s.path, s.reason))
                        .collect();
                    if let Some(obj) = cloned.as_object_mut() {
                        obj.insert("stale_anchors".into(), json!(stale_paths));
                    }
                }
            }
            (*rev, cloned)
        })
        .collect()
}

fn parse_iso_to_ms(raw: &str) -> Option<u64> {
    if raw.trim().is_empty() {
        return None;
    }
    // Lightweight RFC3339 parser without extra deps; falls back cleanly.
    let s = raw.trim().trim_end_matches('Z');
    let (date, time) = s.split_once('T')?;
    let mut d_parts = date.split('-');
    let year: i64 = d_parts.next()?.parse().ok()?;
    let month: i64 = d_parts.next()?.parse().ok()?;
    let day: i64 = d_parts.next()?.parse().ok()?;
    let time_no_frac = time.split('.').next().unwrap_or(time);
    let mut t_parts = time_no_frac.split(':');
    let hour: i64 = t_parts.next()?.parse().ok()?;
    let minute: i64 = t_parts.next()?.parse().ok()?;
    let second: i64 = t_parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let days = tofu_bytes_util::civil::days_from_civil(
        year,
        u32::try_from(month).ok()?,
        u32::try_from(day).ok()?,
    );
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    u64::try_from(secs).ok().map(|v| v.saturating_mul(1000))
}

/// Loads all owner memories:
/// - `global` memories from `owner_memory_v1` (+ one-time import of `<data_root>/memories/global/*.md`)
/// - `project` memories directly from `<workspace>/.tofu/memory/` (single authority, strictly isolated per project!)
///
/// Returns `(version, record_value)` pairs owned by `owner_user_id`.
pub fn load_and_sync_owner_memories(
    client: &StorageV2Client,
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
) -> Result<Vec<(u64, Value)>, String> {
    /// Protocol maximum page size enforced by `record.list` (`1..=1000`).
    const RECORD_LIST_PROTOCOL_MAX_PAGE: usize = 1000;
    let mut rows: Vec<Value> = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut list_payload = json!({
            "namespace": MEMORY_NAMESPACE,
            "include_value": true,
            "limit": RECORD_LIST_PROTOCOL_MAX_PAGE,
        });
        if let Some(ref cursor) = after_key {
            list_payload["after_key"] = Value::String(cursor.clone());
        }
        let listed = client
            .query("record.list", list_payload.as_object(), None, None)
            .map_err(|err| err.diagnostic())?;
        let page = listed
            .as_array()
            .or_else(|| listed.get("items").and_then(Value::as_array))
            .or_else(|| listed.get("records").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();
        let page_len = page.len();
        let last_key = page
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        rows.extend(page);
        if page_len < RECORD_LIST_PROTOCOL_MAX_PAGE {
            break;
        }
        match last_key {
            Some(next) if after_key.as_deref() != Some(next.as_str()) => {
                after_key = Some(next);
            }
            _ => break,
        }
    }

    let project_records: Vec<(u64, Value)> = workspace
        .filter(|ws| ws.is_dir())
        .map(|ws| load_project_memory_records(ws, owner_user_id))
        .unwrap_or_default();
    let current_project_uid = workspace.filter(|ws| ws.is_dir()).and_then(|ws| {
        tofu_memory::project_memory::ProjectMemoryStore::new(ws)
            .read_manifest()
            .ok()
            .flatten()
            .map(|m| m.project_uid)
    });

    let mut out: Vec<(u64, Value)> = Vec::new();
    let mut existing_ids: HashSet<String> = HashSet::new();

    // Repo-native `.tofu/memory/` takes authoritative precedence for project scope.
    for (ver, val) in project_records {
        if let Some(id) = val.get("id").and_then(Value::as_str) {
            existing_ids.insert(id.to_owned());
        }
        out.push((ver, val));
    }

    for row in rows {
        let Some(val) = row.get("value").cloned() else {
            continue;
        };
        if val.get("owner_user_id").and_then(Value::as_u64) != Some(owner_user_id) {
            continue;
        }
        let rec_scope = val.get("scope").and_then(Value::as_str).unwrap_or("global");
        // Strictly isolate project-scoped rows so memories from Project A never leak into Project B.
        if rec_scope == "project" && workspace.is_some() {
            let rec_uid = val.get("project_uid").and_then(Value::as_str);
            if rec_uid.is_none() || rec_uid != current_project_uid.as_deref() {
                continue;
            }
        }
        let version = row.get("version").and_then(Value::as_u64).unwrap_or(1);
        let id = val
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| row.get("key").and_then(Value::as_str))
            .map(str::to_owned);
        if let Some(ref key) = id {
            if !existing_ids.insert(key.clone()) {
                continue;
            }
        }
        out.push((version, val));
    }

    // Legacy global `.md` files import once into `owner_memory_v1`.
    if data_root.is_some() {
        let cache_key = (
            data_root
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            String::new(),
            owner_user_id,
        );
        let should_import = {
            let mut guard = imported_roots_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.insert(cache_key)
        };
        if should_import {
            let disk_records = scan_disk_memories(data_root, None, owner_user_id);
            for rec in disk_records {
                let Some(id) = rec.get("id").and_then(Value::as_str).map(str::to_owned) else {
                    continue;
                };
                if !existing_ids.insert(id.clone()) {
                    continue;
                }
                let put_payload = json!({
                    "namespace": MEMORY_NAMESPACE,
                    "key": id,
                    "value": rec,
                    "expected_version": 0,
                });
                let (put_payload, cmd_id) =
                    flat_memory_import_command_id(owner_user_id, &id, put_payload);
                let ver = client
                    .command("record.put", put_payload.as_object(), Some(&cmd_id), None)
                    .ok()
                    .and_then(|res| res.get("version").and_then(Value::as_u64))
                    .unwrap_or(1);
                out.push((ver, rec));
            }
        }
    }

    Ok(out)
}

use super::process_recovery::MAX_RECEIPT_COMMAND_ID_BYTES;

fn flat_memory_import_command_id(
    owner_user_id: u64,
    id: &str,
    put_payload: Value,
) -> (Value, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), put_payload);
    let mut envelope = Value::Object(envelope);
    envelope.sort_all_objects();
    let digest = sha256_hex(&serde_json::to_vec(&envelope).unwrap_or_default());
    let put_payload = match envelope {
        Value::Object(mut map) => map.remove("payload").unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let candidate = format!("mem-import-flat:{owner_user_id}:{id}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("mem-import-flat:{owner_user_id}:{digest}")
    };
    (put_payload, cmd_id)
}

/// Imports any legacy flat `<data_root>/memories/global/*.md` files into
/// `owner_memory_v1` at most once per `(data_root, owner_user_id)` using
/// idempotent `expected_version: 0` writes (no full `record.list` scan required).
pub fn ensure_legacy_memories_imported(
    client: &StorageV2Client,
    data_root: Option<&Path>,
    owner_user_id: u64,
) {
    let Some(root) = data_root else {
        return;
    };
    let cache_key = (
        root.to_string_lossy().into_owned(),
        String::new(),
        owner_user_id,
    );
    let should_import = {
        let mut guard = imported_roots_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.insert(cache_key)
    };
    if !should_import {
        return;
    }
    let disk_records = scan_disk_memories(Some(root), None, owner_user_id);
    for rec in disk_records {
        let Some(id) = rec.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        let put_payload = json!({
            "namespace": MEMORY_NAMESPACE,
            "key": id,
            "value": rec,
            "expected_version": 0,
        });
        let (put_payload, cmd_id) = flat_memory_import_command_id(owner_user_id, &id, put_payload);
        let _ = client.command("record.put", put_payload.as_object(), Some(&cmd_id), None);
    }
}

/// Searches active owner memories directly via TofuDB's persistent transactional
/// `hybrid_index.search` RPC (zero full `record.list` pull and zero client-side
/// `MemKv` rebuild for durable `owner_memory_v1` records), merging any local
/// repo-native `.tofu/memory/` project records when `workspace` is present.
#[allow(clippy::too_many_arguments)]
pub fn search_owner_memories_via_authority(
    client: &StorageV2Client,
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
    query: &str,
    query_embedding: Option<Vec<f32>>,
    scope_filter: Option<&str>,
    tag_filter: Option<&str>,
    top_k: usize,
    now_ms: u64,
) -> Result<Vec<HybridMemoryHit>, String> {
    ensure_legacy_memories_imported(client, data_root, owner_user_id);
    let limit = top_k.max(1);
    let normalized = normalize_hybrid_index_query(query);

    if normalized.is_empty() && query_embedding.is_none() {
        let project_uid = workspace_project_uid(workspace);
        let records = load_and_sync_owner_memories(client, data_root, workspace, owner_user_id)?;
        return Ok(search_memories_hybrid_for_project(
            owner_user_id,
            project_uid.as_deref(),
            &records,
            "",
            None,
            scope_filter,
            tag_filter,
            limit,
            now_ms,
        ));
    }

    let fetch_limit = if tag_filter.is_some() || workspace.is_some() {
        limit.saturating_mul(4).clamp(limit, 200)
    } else {
        limit
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), json!(owner_user_id));
    payload.insert(
        "namespace".to_owned(),
        Value::String(MEMORY_NAMESPACE.to_owned()),
    );
    if !normalized.is_empty() {
        payload.insert("query".to_owned(), Value::String(normalized.to_owned()));
    }
    if let Some(ref emb) = query_embedding {
        if !emb.is_empty() {
            payload.insert("embedding".to_owned(), json!(emb));
        }
    }
    if let Some(scope) = scope_filter.filter(|s| !s.is_empty() && *s != "all") {
        payload.insert("scope".to_owned(), Value::String(scope.to_owned()));
    }
    payload.insert("limit".to_owned(), json!(fetch_limit));
    payload.insert("include_records".to_owned(), Value::Bool(true));
    payload.insert(
        "temporal_boost".to_owned(),
        json!({
            "reference_time_ms": now_ms,
            "half_life_ms": MEMORY_TEMPORAL_HALF_LIFE_MS,
            "weight": MEMORY_TEMPORAL_BOOST_WEIGHT,
        }),
    );

    // Overlap authority `hybrid_index.search` RPC with loading the incremental
    // local `.tofu/memory/` card cache ONCE (zero duplicate 600-card FUSE stat
    // passes, zero 600-Value clones, and zero redundant `manifest.json` reads).
    let active_ws = (scope_filter != Some("global"))
        .then(|| workspace.filter(|p| p.is_dir()))
        .flatten();
    let (raw_res, local_cards) = std::thread::scope(|scope| {
        let cards_h =
            scope.spawn(|| active_ws.map(|ws| load_cached_project_memory_cards(ws, owner_user_id)));
        let raw_res = client
            .query("hybrid_index.search", Some(&payload), None, None)
            .map_err(|err| err.to_string());
        (raw_res, cards_h.join().ok().flatten())
    });
    let raw = raw_res?;
    let project_uid: Option<String> = local_cards
        .as_ref()
        .map(|c| c.project_uid.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| workspace_project_uid(workspace));

    let mut combined: Vec<HybridMemoryHit> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    if let Some(hits) = raw.get("hits").and_then(Value::as_array) {
        for hit in hits {
            let Some(rec) = hit.get("record") else {
                continue;
            };
            if !is_memory_active(rec, now_ms) {
                continue;
            }
            let rec_scope = rec.get("scope").and_then(Value::as_str).unwrap_or("global");
            if rec_scope == "project" && workspace.is_some() {
                let rec_uid = rec.get("project_uid").and_then(Value::as_str);
                if rec_uid.is_none() || rec_uid != project_uid.as_deref() {
                    continue;
                }
            }
            if !matches_memory_filters(rec, scope_filter, tag_filter) {
                continue;
            }
            let id = rec
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| hit.get("doc_id").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned();
            if !id.is_empty() && !seen_ids.insert(id) {
                continue;
            }
            let version = hit.get("version").and_then(Value::as_u64).unwrap_or(1);
            let score = hit.get("score").and_then(Value::as_f64).unwrap_or(0.0);
            let bm25_score = hit.get("bm25_score").and_then(Value::as_f64);
            let vector_score = hit
                .get("vector_score")
                .and_then(Value::as_f64)
                .map(|v| v as f32);
            let matched_terms = hit
                .get("matched_terms")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            combined.push(HybridMemoryHit {
                memory: enrich_memory_with_version(version, rec),
                score,
                bm25_score,
                vector_score,
                matched_terms,
            });
        }
    }

    // Merge local repo-native `.tofu/memory/` project records when workspace is active.
    // Rank via BM25/hybrid index FIRST without hashing every card's anchored files;
    // staleness is hydrated lazily ONLY on the final top-K matched hits below,
    // reusing the already-loaded `local_cards` Arc (zero Value clones & zero
    // second FUSE stat pass).
    if let Some(cards) = local_cards.as_ref() {
        if !cards.records_without_staleness.is_empty() {
            let local_hits = search_memories_hybrid_for_project(
                owner_user_id,
                project_uid.as_deref(),
                &cards.records_without_staleness,
                normalized,
                query_embedding,
                scope_filter,
                tag_filter,
                limit,
                now_ms,
            );
            for hit in local_hits {
                let id = hit
                    .memory
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if id.is_empty() || seen_ids.insert(id) {
                    combined.push(hit);
                }
            }
        }
    }

    combined.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then_with(|| {
            let ida = a.memory.get("id").and_then(Value::as_str).unwrap_or("");
            let idb = b.memory.get("id").and_then(Value::as_str).unwrap_or("");
            ida.cmp(idb)
        })
    });
    combined.truncate(limit);
    if let Some(ws) = active_ws {
        hydrate_project_memory_hit_staleness_with_cards(
            ws,
            owner_user_id,
            local_cards.as_deref(),
            &mut combined,
        );
    }
    Ok(combined)
}

// ── Exact File-Stamp Caching (Zero TTLs, Exact Stat Invalidation) ───────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    exists: bool,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl FileStamp {
    fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(meta) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    Self {
                        exists: true,
                        dev: meta.dev(),
                        ino: meta.ino(),
                        len: meta.len(),
                        mtime_sec: meta.mtime(),
                        mtime_nsec: meta.mtime_nsec(),
                    }
                }
                #[cfg(not(unix))]
                {
                    let (mtime_sec, mtime_nsec) = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| (d.as_secs() as i64, d.subsec_nanos() as i64))
                        .unwrap_or((0, 0));
                    Self {
                        exists: true,
                        dev: 0,
                        ino: 0,
                        len: meta.len(),
                        mtime_sec,
                        mtime_nsec,
                    }
                }
            }
            Err(_) => Self {
                exists: false,
                dev: 0,
                ino: 0,
                len: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
            },
        }
    }
}

fn stamps_match(watched: &[(PathBuf, FileStamp)]) -> bool {
    watched
        .iter()
        .all(|(path, expected)| FileStamp::of(path) == *expected)
}

#[derive(Clone)]
struct StampedCacheEntry<V> {
    watched: Vec<(PathBuf, FileStamp)>,
    value: V,
}

type EmbeddingConfigCache =
    Mutex<HashMap<PathBuf, StampedCacheEntry<Option<EmbeddingEndpointConfig>>>>;

fn embedding_config_cache() -> &'static EmbeddingConfigCache {
    static CACHE: OnceLock<EmbeddingConfigCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type MyContextCache = Mutex<HashMap<(PathBuf, u64), StampedCacheEntry<Option<String>>>>;

fn my_context_cache() -> &'static MyContextCache {
    static CACHE: OnceLock<MyContextCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type ProjectInstructionsCache = Mutex<HashMap<PathBuf, StampedCacheEntry<Option<String>>>>;

fn project_instructions_cache() -> &'static ProjectInstructionsCache {
    static CACHE: OnceLock<ProjectInstructionsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type SkillsCache = Mutex<
    HashMap<(Option<PathBuf>, Option<PathBuf>), StampedCacheEntry<BTreeMap<String, SkillEntry>>>,
>;

fn enabled_skills_cache() -> &'static SkillsCache {
    static CACHE: OnceLock<SkillsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

struct CachedHybridSkillIndex {
    watched: Vec<(PathBuf, FileStamp)>,
    skills: BTreeMap<String, SkillEntry>,
    index: HybridIndex,
    kv: MemKv,
    read_cache: HybridReadCache,
    fingerprint: [u8; 32],
}

type SkillHybridIndexCache =
    Mutex<HashMap<(Option<PathBuf>, Option<PathBuf>), Arc<CachedHybridSkillIndex>>>;

fn skill_hybrid_index_cache() -> &'static SkillHybridIndexCache {
    static CACHE: OnceLock<SkillHybridIndexCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type ProjectMemoryRecordsCache = Mutex<HashMap<(PathBuf, u64), Arc<CachedProjectMemoryCards>>>;

fn project_memory_records_cache() -> &'static ProjectMemoryRecordsCache {
    static CACHE: OnceLock<ProjectMemoryRecordsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type WorkspaceProjectUidCache = Mutex<HashMap<PathBuf, StampedCacheEntry<Option<String>>>>;

fn workspace_project_uid_cache() -> &'static WorkspaceProjectUidCache {
    static CACHE: OnceLock<WorkspaceProjectUidCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// ── Optional OpenAI-Compatible Embeddings Client ─────────────────────────────

/// Reads optional embedding provider settings from `<data_root>/config/server_config.json`.
pub fn load_embedding_config(data_root: Option<&Path>) -> Option<EmbeddingEndpointConfig> {
    let root = data_root?;
    let candidates = [
        root.join("config").join("server_config.json"),
        root.join("server_config.json"),
    ];
    let key = root.to_path_buf();
    if let Some(cached) = embedding_config_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|entry| stamps_match(&entry.watched))
        .map(|entry| entry.value.clone())
    {
        return cached;
    }
    let watched: Vec<(PathBuf, FileStamp)> = candidates
        .iter()
        .map(|p| (p.clone(), FileStamp::of(p)))
        .collect();
    let mut parsed = None;
    for path in &candidates {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let nested = val.get("embeddings").or_else(|| val.get("embedding"));
        let model = val
            .get("embedding_model")
            .or_else(|| val.get("embeddingModel"))
            .or_else(|| nested.and_then(|n| n.get("model")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let base_url = val
            .get("embedding_base_url")
            .or_else(|| val.get("embeddingBaseUrl"))
            .or_else(|| nested.and_then(|n| n.get("base_url").or_else(|| n.get("baseUrl"))))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let api_key = val
            .get("embedding_api_key")
            .or_else(|| val.get("embeddingApiKey"))
            .or_else(|| nested.and_then(|n| n.get("api_key").or_else(|| n.get("apiKey"))))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let (Some(model), Some(base_url)) = (model, base_url) {
            parsed = Some(EmbeddingEndpointConfig {
                base_url: base_url.trim_end_matches('/').to_owned(),
                model: model.to_owned(),
                api_key,
            });
            break;
        }
    }
    embedding_config_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            StampedCacheEntry {
                watched,
                value: parsed.clone(),
            },
        );
    parsed
}

/// Fetches a dense embedding vector from an OpenAI-compatible `/embeddings` endpoint
/// via the shared `HttpStreamingTransport` + `OutboundRouteService` (`docs/NETWORK.md`).
/// Fails open to `None` when unconfigured or unreachable so BM25+TemporalBoost never stalls.
pub fn fetch_embedding_if_configured(
    owner_user_id: u64,
    data_root: Option<&Path>,
    text: &str,
) -> Option<Vec<f32>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cfg = load_embedding_config(data_root)?;
    let transport = model_transport_for_data_root(owner_user_id, data_root?).ok()?;
    fetch_embedding_with_transport(&cfg, &transport, trimmed, Duration::from_secs(4))
}

/// Calls `<cfg.base_url>/embeddings` using the shared pooled `HttpStreamingTransport`
/// (`docs/NETWORK.md`), honoring enterprise CAs, HTTP/1.1 keep-alive & HTTP/2 pooling,
/// and the process proxy policy for this endpoint without a Settings binding.
pub fn fetch_embedding_from_endpoint(
    cfg: &EmbeddingEndpointConfig,
    text: &str,
    timeout: Duration,
) -> Option<Vec<f32>> {
    use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;
    static TRANSPORT: OnceLock<Option<HttpStreamingTransport>> = OnceLock::new();
    let transport = TRANSPORT
        .get_or_init(|| HttpStreamingTransport::with_environment(ProxyEnvironment::capture()).ok())
        .as_ref()?;
    fetch_embedding_with_transport(cfg, transport, text, timeout)
}

fn fetch_embedding_with_transport(
    cfg: &EmbeddingEndpointConfig,
    transport: &HttpStreamingTransport,
    text: &str,
    _timeout: Duration,
) -> Option<Vec<f32>> {
    let full_url = if cfg.base_url.ends_with("/embeddings") {
        cfg.base_url.clone()
    } else {
        format!("{}/embeddings", cfg.base_url.trim_end_matches('/'))
    };
    let parsed = url::Url::parse(&full_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }

    let body = json!({
        "model": cfg.model,
        "input": truncate_chars(text, 8_000),
    })
    .to_string();

    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    if let Some(ref key) = cfg.api_key {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }

    let sealed = SealedRequest {
        url: full_url,
        headers,
        payload: body.into_bytes(),
        tool_names: Vec::new(),
    };
    let stream = transport
        .open_stream(&sealed, "memory-embedding", &CancelToken::new())
        .ok()?;
    if !(200..300).contains(&stream.status) {
        return None;
    }
    let mut raw_body = Vec::new();
    stream
        .reader
        .take(4 * 1024 * 1024)
        .read_to_end(&mut raw_body)
        .ok()?;
    let decoded_body = String::from_utf8(raw_body).ok()?;
    let parsed_json: Value = serde_json::from_str(decoded_body.trim()).ok()?;
    let vec_val = parsed_json
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("embedding"))
        .or_else(|| parsed_json.get("embedding"))?;
    extract_embedding(Some(vec_val))
}

/// Framing failure while reassembling a `Transfer-Encoding: chunked` body.
///
/// Chunk sizes, chunk data and the reassembled payload are bytes, never `str`
/// slices: a legal chunk boundary may fall inside a multi-byte character, so
/// slicing a `&str` at those offsets would panic. Every variant keeps the
/// figures that failed so callers can report structured diagnostics.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChunkedBodyError {
    /// The chunk-size line carried no hex length.
    InvalidSizeLine { offset: usize },
    /// A chunk declared more bytes than the body still holds.
    Truncated { declared: usize, available: usize },
    /// The reassembled payload is not valid UTF-8.
    InvalidUtf8 { offset: usize },
}

#[cfg(test)]
impl std::fmt::Display for ChunkedBodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSizeLine { offset } => {
                write!(f, "chunked body has an invalid size line at byte {offset}")
            }
            Self::Truncated {
                declared,
                available,
            } => write!(
                f,
                "chunked body declares {declared} bytes but only {available} remain"
            ),
            Self::InvalidUtf8 { offset } => {
                write!(f, "chunked body is not valid UTF-8 at byte {offset}")
            }
        }
    }
}

#[cfg(test)]
fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |idx| idx + 1);
    &bytes[start..end]
}

#[cfg(test)]
fn decode_chunked_http_body(raw: &[u8]) -> Result<String, ChunkedBodyError> {
    let mut out: Vec<u8> = Vec::new();
    let mut rest = raw;
    let mut offset = 0usize;
    while let Some(split) = rest.windows(2).position(|w| w == b"\r\n") {
        let size_hex = rest[..split].split(|b| *b == b';').next().unwrap_or(&[]);
        let size_hex = trim_ascii_whitespace(size_hex);
        let size = match std::str::from_utf8(size_hex)
            .ok()
            .and_then(|text| usize::from_str_radix(text, 16).ok())
        {
            Some(size) => size,
            None => return Err(ChunkedBodyError::InvalidSizeLine { offset }),
        };
        if size == 0 {
            break;
        }
        let data_start = split + 2;
        let available = rest.len().saturating_sub(data_start);
        if available < size {
            return Err(ChunkedBodyError::Truncated {
                declared: size,
                available,
            });
        }
        let data_end = data_start + size;
        out.extend_from_slice(&rest[data_start..data_end]);
        // Trailing CRLF after the chunk data is optional in practice; consume
        // it when present so the next size line parses.
        let consumed = if rest[data_end..].starts_with(b"\r\n") {
            data_end + 2
        } else {
            data_end
        };
        offset += consumed;
        rest = &rest[consumed..];
    }
    String::from_utf8(out).map_err(|error| ChunkedBodyError::InvalidUtf8 {
        offset: error.utf8_error().valid_up_to(),
    })
}

// ── Hybrid Retrieval (`tofu-harness-index`) ──────────────────────────────────

fn composite_memory_text(record: &Value) -> String {
    let name = record.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = record
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = record
        .get("body")
        .or_else(|| record.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let tags = extract_string_list(record.get("tags")).join(" ");
    // Repeat `name` and `tags` once to give title/tag terms natural TF prominence in Okapi BM25.
    format!("{name}\n{name}\n{tags}\n{desc}\n{body}")
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct HybridMemoryCacheKey {
    owner_user_id: u64,
    project_uid: Option<String>,
    expected_dim: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct IndexedMemoryWitness {
    version: u64,
    updated_at_ms: Option<u64>,
    fingerprint: u64,
    has_vector: bool,
}

#[inline]
fn epoch_fingerprint(epoch: u64) -> [u8; 32] {
    let mut fp = [0u8; 32];
    fp[..8].copy_from_slice(&epoch.to_le_bytes());
    fp
}

struct CachedHybridMemoryIndex {
    index: HybridIndex,
    kv: MemKv,
    /// Exact-invalidation read cache keyed strictly by `epoch_fingerprint(mutation_epoch)`.
    /// Cleared atomically under the write lock whenever `mutation_epoch` advances so
    /// queries incur zero full-KV BLAKE3 hashing and stale epochs are reclaimed immediately.
    read_cache: HybridReadCache,
    mutation_epoch: u64,
    /// Exact per-document witness `(version, updated_at_ms, fingerprint, has_vector)`
    /// so unchanged durable memories (`version > 0` with matching `(version, updated_at_ms)`)
    /// fast-path without calling `extract_embedding` or `composite_memory_text`, while
    /// any addition, edit, expiration, or deletion is reflected immediately via
    /// incremental `upsert`/`upsert_batch`/`delete`.
    indexed: HashMap<String, IndexedMemoryWitness>,
    indexed_vectors: usize,
}

type HybridMemoryCacheMap = HashMap<HybridMemoryCacheKey, Arc<RwLock<CachedHybridMemoryIndex>>>;

fn hybrid_memory_index_cache() -> &'static Mutex<HybridMemoryCacheMap> {
    static CACHE: OnceLock<Mutex<HybridMemoryCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn memory_doc_fingerprint(text: &str, doc_scope: &str, embedding: Option<&[f32]>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    doc_scope.hash(&mut hasher);
    text.hash(&mut hasher);
    if let Some(emb) = embedding {
        emb.len().hash(&mut hasher);
        for &v in emb {
            v.to_bits().hash(&mut hasher);
        }
    } else {
        0usize.hash(&mut hasher);
    }
    hasher.finish()
}

fn enrich_memory_with_version(version: u64, val: &Value) -> Value {
    let mut enriched = val.clone();
    if let Some(obj) = enriched.as_object_mut() {
        obj.insert("version".into(), json!(version));
    }
    enriched
}

fn infer_project_uid(memories: &[(u64, Value)]) -> Option<String> {
    memories.iter().find_map(|(_, val)| {
        (val.get("scope").and_then(Value::as_str) == Some("project"))
            .then(|| {
                val.get("project_uid")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .flatten()
    })
}

pub(crate) fn workspace_project_uid(workspace: Option<&Path>) -> Option<String> {
    let ws = workspace.filter(|ws| ws.is_dir())?;
    let key = ws.to_path_buf();
    if let Some(cached) = workspace_project_uid_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|entry| stamps_match(&entry.watched))
        .map(|entry| entry.value.clone())
    {
        return cached;
    }
    let manifest_path = ws.join(".tofu").join("memory").join("manifest.json");
    let stamp = FileStamp::of(&manifest_path);
    let uid = tofu_memory::project_memory::ProjectMemoryStore::new(ws)
        .read_manifest()
        .ok()
        .flatten()
        .map(|m| m.project_uid)
        .filter(|s| !s.is_empty());
    workspace_project_uid_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            StampedCacheEntry {
                watched: vec![(manifest_path, stamp)],
                value: uid.clone(),
            },
        );
    uid
}

fn matches_memory_filters(
    val: &Value,
    scope_filter: Option<&str>,
    tag_filter: Option<&str>,
) -> bool {
    if let Some(want_scope) = scope_filter {
        if val.get("scope").and_then(Value::as_str) != Some(want_scope) {
            return false;
        }
    }
    if let Some(want_tag) = tag_filter {
        let tags = extract_string_list(val.get("tags"));
        if !tags.iter().any(|t| t.eq_ignore_ascii_case(want_tag)) {
            return false;
        }
    }
    true
}

/// Runs `tofu-harness-index` hybrid search (CJK+code Okapi BM25, HNSW vector ANN, RRF,
/// and 30-day `TemporalBoost`) over owner memory records using an incremental,
/// exact-invalidation cached `HybridIndex` (zero full rebuilds across turns).
#[allow(clippy::too_many_arguments)]
pub fn search_memories_hybrid(
    owner_user_id: u64,
    memories: &[(u64, Value)],
    query: &str,
    query_embedding: Option<Vec<f32>>,
    scope_filter: Option<&str>,
    tag_filter: Option<&str>,
    top_k: usize,
    now_ms: u64,
) -> Vec<HybridMemoryHit> {
    let inferred = infer_project_uid(memories);
    search_memories_hybrid_for_project(
        owner_user_id,
        inferred.as_deref(),
        memories,
        query,
        query_embedding,
        scope_filter,
        tag_filter,
        top_k,
        now_ms,
    )
}

/// Project-isolated hybrid memory search keyed strictly by
/// `(owner_user_id, project_uid, expected_dim)` with per-key `RwLock` sharding
/// and query-time `scope_filter`/`tag_filter` evaluation so distinct filter
/// combinations reuse ONE canonical index without cross-project eviction.
#[allow(clippy::too_many_arguments)]
pub fn search_memories_hybrid_for_project(
    owner_user_id: u64,
    project_uid: Option<&str>,
    memories: &[(u64, Value)],
    query: &str,
    query_embedding: Option<Vec<f32>>,
    scope_filter: Option<&str>,
    tag_filter: Option<&str>,
    top_k: usize,
    now_ms: u64,
) -> Vec<HybridMemoryHit> {
    let limit = top_k.max(1);
    let mut active: Vec<(String, u64, &Value)> = Vec::new();
    let mut filtered_by_id: HashMap<String, (u64, &Value)> = HashMap::new();
    let mut filtered_active: Vec<(String, u64, &Value)> = Vec::new();

    for (idx, (version, val)) in memories.iter().enumerate() {
        if !is_memory_active(val, now_ms) {
            continue;
        }
        let id = val
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("mem-{idx}"));
        if matches_memory_filters(val, scope_filter, tag_filter) {
            filtered_by_id.insert(id.clone(), (*version, val));
            filtered_active.push((id.clone(), *version, val));
        }
        active.push((id, *version, val));
    }

    if filtered_active.is_empty() {
        return Vec::new();
    }

    let trimmed_query = query.trim();
    if trimmed_query.is_empty() && query_embedding.is_none() {
        filtered_active.sort_by(|a, b| {
            let ta =
                a.2.get("updated_at_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            let tb =
                b.2.get("updated_at_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            let ra =
                a.2.get("recurrence_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
            let rb =
                b.2.get("recurrence_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
            tb.cmp(&ta)
                .then_with(|| rb.cmp(&ra))
                .then_with(|| a.0.cmp(&b.0))
        });
        return filtered_active
            .into_iter()
            .take(limit)
            .map(|(_, version, val)| HybridMemoryHit {
                memory: enrich_memory_with_version(version, val),
                score: 1.0,
                bm25_score: None,
                vector_score: None,
                matched_terms: Vec::new(),
            })
            .collect();
    }

    let expected_dim = query_embedding.as_ref().map(Vec::len).or_else(|| {
        active.iter().find_map(|(_, _, v)| {
            v.get("embedding")
                .and_then(Value::as_array)
                .filter(|arr| !arr.is_empty())
                .map(Vec::len)
        })
    });

    let normalized_project_uid = project_uid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let cache_key = HybridMemoryCacheKey {
        owner_user_id,
        project_uid: normalized_project_uid,
        expected_dim,
    };

    let entry_lock: Arc<RwLock<CachedHybridMemoryIndex>> = {
        let mut cache = hybrid_memory_index_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(cache.entry(cache_key).or_insert_with(|| {
            let scope = IndexScope::for_owner("default", &owner_user_id.to_string(), "memories")
                .unwrap_or_else(|_| IndexScope::from_prefix(b"memories").expect("static prefix"));
            Arc::new(RwLock::new(CachedHybridMemoryIndex {
                index: HybridIndex::cosine(scope),
                kv: MemKv::new(),
                read_cache: HybridReadCache::new(),
                mutation_epoch: 0,
                indexed: HashMap::new(),
                indexed_vectors: 0,
            }))
        }))
    };

    // Push non-empty `scope_filter` directly into `HybridQuery.namespace` so BM25 & HNSW
    // prune non-matching scopes natively without inflating `search_top_k = active.len()`.
    // Only inflate `search_top_k` when post-filtering by `tag_filter` (or an empty scope filter).
    let push_scope_filter = scope_filter.filter(|s| !s.is_empty());
    let needs_post_filter_expansion =
        tag_filter.is_some() || (scope_filter.is_some() && push_scope_filter.is_none());
    let search_top_k = if needs_post_filter_expansion {
        active.len().max(limit)
    } else {
        limit
    };

    let build_query = |indexed_vectors: usize, emb: Option<Vec<f32>>| -> Option<HybridQuery> {
        let effective_emb = if indexed_vectors > 0 { emb } else { None };
        let mut hybrid_query = match (trimmed_query.is_empty(), effective_emb) {
            (false, Some(emb)) => HybridQuery::hybrid(trimmed_query, emb, search_top_k),
            (false, None) => HybridQuery::text(trimmed_query, search_top_k),
            (true, Some(emb)) => HybridQuery::vector(emb, search_top_k),
            (true, None) => return None,
        };
        hybrid_query.namespace = push_scope_filter.map(str::to_owned);
        hybrid_query.temporal_boost = Some(TemporalBoost {
            reference_time_ms: now_ms,
            half_life_ms: MEMORY_TEMPORAL_HALF_LIFE_MS,
            weight: MEMORY_TEMPORAL_BOOST_WEIGHT,
        });
        Some(hybrid_query)
    };

    // Fast path: check witness under shared read lock (zero writer contention
    // and zero `extract_embedding` / `composite_memory_text` work for unchanged
    // durable memories).
    let witness_matches_fast = |entry: &CachedHybridMemoryIndex| -> bool {
        if entry.indexed.len() != active.len() {
            return false;
        }
        for (id, version, rec) in &active {
            let Some(existing) = entry.indexed.get(id.as_str()) else {
                return false;
            };
            let updated_ms = rec.get("updated_at_ms").and_then(Value::as_u64);
            if *version > 0 && updated_ms.is_some() {
                if existing.version == *version && existing.updated_at_ms == updated_ms {
                    continue;
                }
                return false;
            }
            let emb = extract_embedding(rec.get("embedding"))
                .filter(|v| expected_dim.is_some_and(|dim| v.len() == dim));
            let doc_scope = rec.get("scope").and_then(Value::as_str).unwrap_or("");
            let text = composite_memory_text(rec);
            let fp = memory_doc_fingerprint(&text, doc_scope, emb.as_deref());
            if existing.version != *version
                || existing.updated_at_ms != updated_ms
                || existing.fingerprint != fp
            {
                return false;
            }
        }
        true
    };

    let hits = {
        let read_guard = entry_lock.read().unwrap_or_else(|e| e.into_inner());
        if witness_matches_fast(&read_guard) {
            let fp = epoch_fingerprint(read_guard.mutation_epoch);
            match build_query(read_guard.indexed_vectors, query_embedding.clone()) {
                Some(q) => read_guard
                    .index
                    .search_cached(&read_guard.kv, &read_guard.read_cache, fp, &q)
                    .unwrap_or_default(),
                None => return Vec::new(),
            }
        } else {
            drop(read_guard);
            let mut write_guard = entry_lock.write().unwrap_or_else(|e| e.into_inner());
            let entry = &mut *write_guard;

            let active_ids: HashSet<&str> = active.iter().map(|(id, _, _)| id.as_str()).collect();
            let stale_ids: Vec<String> = entry
                .indexed
                .keys()
                .filter(|id| !active_ids.contains(id.as_str()))
                .cloned()
                .collect();
            let mut mutated = !stale_ids.is_empty();
            for stale_id in stale_ids {
                let _ = entry.index.delete(&mut entry.kv, &stale_id);
                if let Some(prev) = entry.indexed.remove(&stale_id) {
                    if prev.has_vector {
                        entry.indexed_vectors = entry.indexed_vectors.saturating_sub(1);
                    }
                }
            }

            let mut pending_docs: Vec<HybridDoc> = Vec::new();
            let mut pending_witnesses: Vec<(String, IndexedMemoryWitness)> = Vec::new();
            for (id, version, rec) in &active {
                let updated_ms = rec.get("updated_at_ms").and_then(Value::as_u64);
                // Durable version fast path: skip `extract_embedding` and
                // `composite_memory_text` completely when `(version, updated_at_ms)` matches.
                if *version > 0 && updated_ms.is_some() {
                    if let Some(existing) = entry.indexed.get(id.as_str()) {
                        if existing.version == *version && existing.updated_at_ms == updated_ms {
                            continue;
                        }
                    }
                }
                let emb = extract_embedding(rec.get("embedding"))
                    .filter(|v| expected_dim.is_some_and(|dim| v.len() == dim));
                let has_vector = emb.is_some();
                let doc_scope = rec.get("scope").and_then(Value::as_str).unwrap_or("");
                let ts = updated_ms
                    .or_else(|| rec.get("created_at_ms").and_then(Value::as_u64))
                    .unwrap_or(now_ms);
                let text = composite_memory_text(rec);
                let witness = IndexedMemoryWitness {
                    version: *version,
                    updated_at_ms: updated_ms,
                    fingerprint: memory_doc_fingerprint(&text, doc_scope, emb.as_deref()),
                    has_vector,
                };
                if entry.indexed.get(id.as_str()) != Some(&witness) {
                    pending_docs.push(HybridDoc {
                        id: id.clone(),
                        text,
                        embedding: emb,
                        namespace: doc_scope.to_owned(),
                        metadata: Value::Null,
                        created_at_ms: ts,
                    });
                    pending_witnesses.push((id.clone(), witness));
                }
            }

            if !pending_docs.is_empty() {
                mutated = true;
                if pending_docs.len() == 1 {
                    let doc = pending_docs.pop().expect("len == 1");
                    let _ = entry.index.upsert(&mut entry.kv, doc);
                } else if entry
                    .index
                    .upsert_batch(&mut entry.kv, &pending_docs)
                    .is_err()
                {
                    for doc in pending_docs {
                        let _ = entry.index.upsert(&mut entry.kv, doc);
                    }
                }
                for (id, witness) in pending_witnesses {
                    let has_vector = witness.has_vector;
                    if let Some(prev) = entry.indexed.insert(id, witness) {
                        if prev.has_vector {
                            entry.indexed_vectors = entry.indexed_vectors.saturating_sub(1);
                        }
                    }
                    if has_vector {
                        entry.indexed_vectors = entry.indexed_vectors.saturating_add(1);
                    }
                }
            }

            if mutated {
                entry.mutation_epoch = entry.mutation_epoch.wrapping_add(1);
                entry.read_cache.clear();
            }

            let fp = epoch_fingerprint(entry.mutation_epoch);
            match build_query(entry.indexed_vectors, query_embedding) {
                Some(q) => entry
                    .index
                    .search_cached(&entry.kv, &entry.read_cache, fp, &q)
                    .unwrap_or_default(),
                None => return Vec::new(),
            }
        }
    };

    hits.into_iter()
        .filter_map(|hit| {
            let (version, val) = filtered_by_id.remove(&hit.doc_id)?;
            Some(HybridMemoryHit {
                memory: enrich_memory_with_version(version, val),
                score: hit.score,
                bm25_score: hit.bm25_score,
                vector_score: hit.vector_score,
                matched_terms: hit.matched_terms,
            })
        })
        .take(limit)
        .collect()
}

// ── Mem0 Dedup + 3x Graduation + Zep Bi-Temporal Write Consolidation ────────

fn token_jaccard_pretokenized(set_a: &HashSet<String>, b: &str) -> f64 {
    if set_a.is_empty() {
        return 0.0;
    }
    let set_b: HashSet<String> = tokenize(b).into_iter().collect();
    if set_b.is_empty() {
        return 0.0;
    }
    let inter = set_a.intersection(&set_b).count() as f64;
    let union = (set_a.len() + set_b.len()) as f64 - inter;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

/// Consolidates a proposed memory write against existing owner memories:
/// - Handles explicit `supersedes_id` bi-temporal invalidation (`status = "superseded"`,
///   `invalidated_at_ms`, `superseded_by`).
/// - Deduplicates near-identical active memories in the same scope (Mem0 Jaccard >= 0.72
///   or exact normalized title), merging tags/body and incrementing `recurrence_count`.
/// - Emits a `graduation_proposal` once `recurrence_count >= 3`.
pub fn consolidate_memory_write(
    existing: &[(u64, Value)],
    input: MemoryWriteInput<'_>,
) -> ConsolidatedMemoryWrite {
    // 1. Handle explicit bi-temporal superseding (`supersedes_id`).
    let mut superseded_update = None;
    let supersedes_target = input.supersedes_id.map(str::trim).filter(|s| !s.is_empty());

    // 2. Check for Mem0 near-duplicate merge unless explicitly superseding an old fact.
    // Pre-tokenize the candidate once lazily instead of re-tokenizing on every existing record.
    let mut candidate_tokens: Option<HashSet<String>> = None;
    let mut matched_dup: Option<(u64, Value, f64)> = None;
    if supersedes_target.is_none() {
        for (version, rec) in existing {
            if !is_memory_active(rec, input.now_ms) {
                continue;
            }
            if rec.get("scope").and_then(Value::as_str).unwrap_or("global") != input.scope {
                continue;
            }
            let existing_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
            if let Some(req_id) = input.requested_id {
                if existing_id == req_id {
                    matched_dup = Some((*version, rec.clone(), 1.0));
                    break;
                }
            }
            let existing_name = rec.get("name").and_then(Value::as_str).unwrap_or("");
            let exact_title = !input.name.is_empty()
                && existing_name.trim().eq_ignore_ascii_case(input.name.trim());
            let sim = if exact_title {
                1.0
            } else {
                let tokens_a = candidate_tokens.get_or_insert_with(|| {
                    let candidate_text =
                        format!("{} {} {}", input.name, input.description, input.body);
                    tokenize(&candidate_text).into_iter().collect()
                });
                let existing_text = format!(
                    "{} {} {}",
                    existing_name,
                    rec.get("description").and_then(Value::as_str).unwrap_or(""),
                    rec.get("body").and_then(Value::as_str).unwrap_or(""),
                );
                token_jaccard_pretokenized(tokens_a, &existing_text)
            };
            if sim >= MEM0_DEDUP_JACCARD_THRESHOLD {
                let replace = matched_dup.as_ref().is_none_or(|(_, _, best)| sim > *best);
                if replace {
                    matched_dup = Some((*version, rec.clone(), sim));
                }
            }
        }
    }

    if let Some((version, mut rec, _sim)) = matched_dup {
        let memory_id = rec
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| input.generated_id.to_owned());
        let prev_count = rec
            .get("recurrence_count")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let next_count = prev_count.saturating_add(1);
        let graduation_proposal = (next_count >= MEMORY_GRADUATION_RECURRENCE_THRESHOLD).then(|| {
            format!(
                "Lesson '{memory_id}' has recurred {next_count} times; promote to a durable SKILL.md, AGENTS.md rule, or My Context work_rule."
            )
        });

        let mut merged_tags = extract_string_list(rec.get("tags"));
        for tag in input.tags {
            if !merged_tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                merged_tags.push(tag);
            }
        }

        if let Some(obj) = rec.as_object_mut() {
            if !input.name.is_empty() {
                obj.insert("name".into(), json!(input.name));
            }
            if !input.description.is_empty() {
                obj.insert("description".into(), json!(input.description));
            }
            let prev_body = obj
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !input.body.is_empty() && input.body != prev_body {
                if input.body.len() >= prev_body.len() || prev_body.is_empty() {
                    obj.insert("body".into(), json!(input.body));
                } else if !prev_body.contains(input.body) {
                    obj.insert(
                        "body".into(),
                        json!(format!("{prev_body}\n\n{}", input.body)),
                    );
                }
            }
            obj.insert("tags".into(), json!(merged_tags));
            obj.insert("recurrence_count".into(), json!(next_count));
            obj.insert("updated_at_ms".into(), json!(input.now_ms));
            obj.entry("valid_from_ms".to_owned())
                .or_insert_with(|| json!(input.now_ms));
            obj.insert("status".into(), json!("active"));
            if let Some(emb) = input.embedding {
                obj.insert("embedding".into(), json!(emb));
            }
            if let Some(ref proposal) = graduation_proposal {
                obj.insert("graduation_proposal".into(), json!(proposal));
            }
        }

        return ConsolidatedMemoryWrite {
            action: "merged",
            memory_id,
            record: rec,
            expected_version: version,
            merged_from_existing: true,
            recurrence_count: next_count,
            graduation_proposal,
            superseded_update: None,
        };
    }

    let memory_id = input
        .requested_id
        .map(str::to_owned)
        .unwrap_or_else(|| input.generated_id.to_owned());

    if let Some(old_id) = supersedes_target {
        if let Some((old_ver, old_rec)) = existing
            .iter()
            .find(|(_, r)| r.get("id").and_then(Value::as_str) == Some(old_id))
        {
            let mut updated_old = old_rec.clone();
            if let Some(obj) = updated_old.as_object_mut() {
                obj.insert("status".into(), json!("superseded"));
                obj.insert("invalidated_at_ms".into(), json!(input.now_ms));
                obj.insert("superseded_by".into(), json!(memory_id));
                obj.insert("updated_at_ms".into(), json!(input.now_ms));
            }
            superseded_update = Some((old_id.to_owned(), *old_ver, updated_old));
        }
    }

    let mut obj = Map::new();
    obj.insert("id".into(), json!(memory_id));
    obj.insert("owner_user_id".into(), json!(input.owner_user_id));
    obj.insert("name".into(), json!(input.name));
    obj.insert("description".into(), json!(input.description));
    obj.insert("body".into(), json!(input.body));
    obj.insert("tags".into(), json!(input.tags));
    obj.insert("scope".into(), json!(input.scope));
    obj.insert("enabled".into(), json!(true));
    obj.insert("status".into(), json!("active"));
    obj.insert("recurrence_count".into(), json!(1));
    obj.insert("valid_from_ms".into(), json!(input.now_ms));
    obj.insert("created_at_ms".into(), json!(input.now_ms));
    obj.insert("updated_at_ms".into(), json!(input.now_ms));
    if let Some(old_id) = supersedes_target {
        obj.insert("supersedes_id".into(), json!(old_id));
    }
    if let Some(emb) = input.embedding {
        obj.insert("embedding".into(), json!(emb));
    }

    ConsolidatedMemoryWrite {
        action: if superseded_update.is_some() {
            "superseded_and_created"
        } else {
            "created"
        },
        memory_id,
        record: Value::Object(obj),
        expected_version: 0,
        merged_from_existing: false,
        recurrence_count: 1,
        graduation_proposal: None,
        superseded_update,
    }
}

// ── Layer 1 Stable Session Context (`My Context` + `AGENTS.md` + `skills_index`) ─

fn load_my_context_markdown(data_root: &Path, owner_user_id: u64) -> Option<String> {
    let key = (data_root.to_path_buf(), owner_user_id);
    if let Some(cached) = my_context_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|entry| stamps_match(&entry.watched))
        .map(|entry| entry.value.clone())
    {
        return cached;
    }

    let scope = sanitize_profile_scope(&owner_user_id.to_string());
    let scoped_dir = data_root.join("memories").join("profiles").join(scope);
    let mut json_candidates = vec![scoped_dir.join(".tofu_user_context.json")];
    if owner_user_id <= 1 {
        json_candidates.push(data_root.join("memories").join(".tofu_user_context.json"));
    }
    let mut md_candidates = vec![scoped_dir.join(".tofu_user_profile.md")];
    if owner_user_id <= 1 {
        md_candidates.push(data_root.join("memories").join(".tofu_user_profile.md"));
    }
    let watched: Vec<(PathBuf, FileStamp)> = json_candidates
        .iter()
        .chain(md_candidates.iter())
        .map(|p| (p.clone(), FileStamp::of(p)))
        .collect();

    let mut result = None;
    for path in &json_candidates {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(items) = doc.get("items").and_then(Value::as_array) else {
            continue;
        };
        let mut work_rules = Vec::new();
        let mut prefs = Vec::new();
        let mut identities = Vec::new();
        let mut grants = Vec::new();
        for item in items {
            let status_ok = matches!(
                item.get("status").and_then(Value::as_str),
                None | Some("active")
            );
            if !status_ok {
                continue;
            }
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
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
                    if !cond.is_empty() && !act.is_empty() {
                        work_rules.push(format!("- WHEN: {cond} -> DO: {act}"));
                    }
                }
                "response_preference" => {
                    if let Some(t) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        prefs.push(format!("- {t}"));
                    }
                }
                "identity" => {
                    if let Some(t) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        identities.push(format!("- {t}"));
                    }
                }
                "delegation_grant" => {
                    if let Some(t) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        grants.push(format!("- {t}"));
                    }
                }
                _ => {}
            }
        }
        let mut parts = Vec::new();
        if !work_rules.is_empty() {
            parts.push(format!("### Work Rules\n{}", work_rules.join("\n")));
        }
        if !prefs.is_empty() {
            parts.push(format!("### Preferences\n{}", prefs.join("\n")));
        }
        if !identities.is_empty() {
            parts.push(format!("### Identity\n{}", identities.join("\n")));
        }
        if !grants.is_empty() {
            parts.push(format!("### Delegation Grants\n{}", grants.join("\n")));
        }
        if !parts.is_empty() {
            result = Some(parts.join("\n\n"));
            break;
        }
    }

    // Legacy markdown profile fallback (complete sections, never mid-sentence clipped).
    if result.is_none() {
        for path in &md_candidates {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if !raw.trim().is_empty() {
                    result = Some(render_markdown_with_section_overflow(
                        raw.trim(),
                        path,
                        SKILL_INLINE_SECTION_COUNT,
                    ));
                    break;
                }
            }
        }
    }

    my_context_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            StampedCacheEntry {
                watched,
                value: result.clone(),
            },
        );
    result
}

fn load_project_instruction_files(workspace: &Path) -> Option<String> {
    let key = workspace.to_path_buf();
    if let Some(cached) = project_instructions_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|entry| stamps_match(&entry.watched))
        .map(|entry| entry.value.clone())
    {
        return cached;
    }

    let candidates = [
        ("AGENTS.md", workspace.join("AGENTS.md")),
        (".tofu/AGENTS.md", workspace.join(".tofu").join("AGENTS.md")),
        ("CLAUDE.md", workspace.join("CLAUDE.md")),
    ];
    let watched: Vec<(PathBuf, FileStamp)> = candidates
        .iter()
        .map(|(_, path)| (path.clone(), FileStamp::of(path)))
        .collect();
    let mut parts = Vec::new();
    let mut seen_content = HashSet::new();
    for (label, path) in &candidates {
        let Ok(raw) = std::fs::read_to_string(path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen_content.insert(sha256_hex(trimmed.as_bytes())) {
            continue;
        }
        parts.push(format!("### {label}\n{trimmed}"));
    }
    let result = if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    };
    project_instructions_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            StampedCacheEntry {
                watched,
                value: result.clone(),
            },
        );
    result
}

#[derive(Debug, Clone)]
struct SkillEntry {
    id: String,
    name: String,
    description: String,
    body: String,
    source_path: PathBuf,
    triggers: Vec<String>,
    path_patterns: Vec<String>,
}

/// One enabled skill activated for the current turn into Layer 4
/// (`<system_turn_context>`) without touching the Layer-1..3 KV-cache prefix.
#[derive(Debug, Clone)]
pub struct MatchedSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub source_path: PathBuf,
    pub activation: &'static str,
    pub matched_reason: String,
}

fn discover_enabled_skills_with_stamps(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
) -> (BTreeMap<String, SkillEntry>, Vec<(PathBuf, FileStamp)>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(root) = data_root {
        roots.push(root.join("skills").join("global"));
    }
    // Workspace skills override global skills with the same id.
    if let Some(ws) = workspace {
        roots.push(ws.join(".tofu").join("skills"));
    }
    let mut watched: Vec<(PathBuf, FileStamp)> = Vec::new();
    let mut skills = BTreeMap::new();
    for dir in roots {
        watched.push((dir.clone(), FileStamp::of(&dir)));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        for sub in subdirs {
            watched.push((sub.clone(), FileStamp::of(&sub)));
            let skill_file = sub.join("SKILL.md");
            watched.push((skill_file.clone(), FileStamp::of(&skill_file)));
            if !skill_file.is_file() {
                continue;
            }
            let Some(id) = sub.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if id.starts_with('.') {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&skill_file) else {
                continue;
            };
            let parsed = parse_markdown_frontmatter(&raw);
            let enabled = parsed
                .fields
                .get("enabled")
                .map(|s| !matches!(s.to_ascii_lowercase().as_str(), "false" | "0" | "no"))
                .unwrap_or(true);
            if !enabled {
                skills.remove(id);
                continue;
            }
            let name = parsed
                .fields
                .get("name")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.to_owned());
            let description = parsed
                .fields
                .get("description")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    parsed
                        .body
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(str::to_owned)
                        .unwrap_or_else(|| name.clone())
                });
            let mut triggers = Vec::new();
            for key in ["triggers", "keywords", "tags"] {
                if let Some(items) = parsed.list_fields.get(key) {
                    for item in items {
                        if !triggers
                            .iter()
                            .any(|t: &String| t.eq_ignore_ascii_case(item))
                        {
                            triggers.push(item.clone());
                        }
                    }
                }
            }
            let mut path_patterns = Vec::new();
            for key in ["paths", "globs", "file_patterns"] {
                if let Some(items) = parsed.list_fields.get(key) {
                    for item in items {
                        if !path_patterns.contains(item) {
                            path_patterns.push(item.clone());
                        }
                    }
                }
            }
            skills.insert(
                id.to_owned(),
                SkillEntry {
                    id: id.to_owned(),
                    name,
                    description,
                    body: parsed.body,
                    source_path: skill_file,
                    triggers,
                    path_patterns,
                },
            );
        }
    }
    (skills, watched)
}

fn discover_enabled_skills(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
) -> BTreeMap<String, SkillEntry> {
    let key = (
        data_root.map(Path::to_path_buf),
        workspace.map(Path::to_path_buf),
    );
    if let Some(cached) = enabled_skills_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|entry| stamps_match(&entry.watched))
        .map(|entry| entry.value.clone())
    {
        return cached;
    }

    let (skills, watched) = discover_enabled_skills_with_stamps(data_root, workspace);
    enabled_skills_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            StampedCacheEntry {
                watched,
                value: skills.clone(),
            },
        );
    skills
}

fn load_or_build_skill_hybrid_index(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
) -> Arc<CachedHybridSkillIndex> {
    let key = (
        data_root.map(Path::to_path_buf),
        workspace.map(Path::to_path_buf),
    );
    {
        let cache = skill_hybrid_index_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key) {
            if stamps_match(&entry.watched) {
                return Arc::clone(entry);
            }
        }
    }

    let (skills, watched) = discover_enabled_skills_with_stamps(data_root, workspace);
    let scope = IndexScope::from_prefix(b"skills_auto_v1")
        .unwrap_or_else(|_| IndexScope::from_prefix(b"skills").expect("static prefix"));
    let index = HybridIndex::cosine(scope);
    let mut kv = MemKv::new();
    let mut docs = Vec::with_capacity(skills.len());
    for skill in skills.values() {
        let triggers_str = skill.triggers.join(" ");
        let paths_str = skill.path_patterns.join(" ");
        let text = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            skill.id, skill.name, triggers_str, triggers_str, skill.description, paths_str
        );
        docs.push(HybridDoc {
            id: skill.id.clone(),
            text,
            embedding: None,
            namespace: "skills".to_owned(),
            metadata: Value::Null,
            created_at_ms: 0,
        });
    }
    if !docs.is_empty() && index.upsert_batch(&mut kv, &docs).is_err() {
        for doc in docs {
            let _ = index.upsert(&mut kv, doc);
        }
    }
    let fingerprint = kv.root_fingerprint();
    let built = Arc::new(CachedHybridSkillIndex {
        watched: watched.clone(),
        skills: skills.clone(),
        index,
        kv,
        read_cache: HybridReadCache::new(),
        fingerprint,
    });
    enabled_skills_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key.clone(),
            StampedCacheEntry {
                watched,
                value: skills,
            },
        );
    skill_hybrid_index_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::clone(&built));
    built
}

fn extract_prompt_path_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_tok in text.split_whitespace() {
        let cleaned = raw_tok
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '`' | '"'
                        | '\''
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | ','
                        | ';'
                        | ':'
                        | '<'
                        | '>'
                        | '@'
                )
            })
            .trim_end_matches('.');
        if cleaned.is_empty() || cleaned.starts_with("http://") || cleaned.starts_with("https://") {
            continue;
        }
        let looks_like_path = cleaned.contains('/')
            || cleaned.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && !ext.is_empty()
                    && ext.len() <= 10
                    && ext.chars().all(|c| c.is_ascii_alphanumeric())
            });
        if looks_like_path && seen.insert(cleaned.to_owned()) {
            out.push(cleaned.to_owned());
        }
    }
    out
}

fn contains_trigger_phrase(text_lower: &str, trigger_lower: &str) -> bool {
    let needle = trigger_lower.trim();
    if needle.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = text_lower[start..].find(needle) {
        let abs = start + rel;
        let end = abs + needle.len();
        let before_ok = abs == 0
            || !text_lower[..abs]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let after_ok = end == text_lower.len()
            || !text_lower[end..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len().max(1);
    }
    false
}

/// Match enabled skills for `user_text` via:
/// 1. Explicit `$skill-id` mentions (`activation = "explicit"`),
/// 2. File-path glob patterns (`activation = "auto_path"`),
/// 3. Declared trigger keywords (`activation = "auto_trigger"`),
/// 4. Exact `FileStamp`-invalidated `HybridIndex` BM25 search over `(id, name,
///    description, triggers, paths)` (`activation = "auto_hybrid"`).
///
/// Results are injected strictly into Layer-4 `<system_turn_context>`, keeping
/// Layers 1–3 100% byte-identical for KV-cache prefix hits.
pub fn match_skills_for_turn(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    user_text: &str,
) -> Vec<MatchedSkill> {
    let trimmed = user_text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let cached = load_or_build_skill_hybrid_index(data_root, workspace);
    if cached.skills.is_empty() {
        return Vec::new();
    }

    let mut matched: Vec<MatchedSkill> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    // 1. Explicit `$skill-id` mentions always activate first.
    for id in extract_explicit_skill_mentions(trimmed) {
        if let Some(skill) = cached.skills.get(&id) {
            if seen_ids.insert(skill.id.clone()) {
                matched.push(MatchedSkill {
                    id: skill.id.clone(),
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    body: skill.body.clone(),
                    source_path: skill.source_path.clone(),
                    activation: "explicit",
                    matched_reason: format!("explicit mention ${}", skill.id),
                });
            }
        }
    }

    // 2. File-path pattern auto-activation (`paths` / `globs` / `file_patterns`).
    let path_tokens = extract_prompt_path_tokens(trimmed);
    if !path_tokens.is_empty() {
        for skill in cached.skills.values() {
            if seen_ids.contains(&skill.id) || skill.path_patterns.is_empty() {
                continue;
            }
            let hit_path = path_tokens.iter().find_map(|tok| {
                skill
                    .path_patterns
                    .iter()
                    .find(|pat| super::hooks_declarative::glob_match(pat, tok))
                    .map(|pat| (tok.as_str(), pat.as_str()))
            });
            if let Some((tok, pat)) = hit_path {
                seen_ids.insert(skill.id.clone());
                matched.push(MatchedSkill {
                    id: skill.id.clone(),
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    body: skill.body.clone(),
                    source_path: skill.source_path.clone(),
                    activation: "auto_path",
                    matched_reason: format!("path `{tok}` matched `{pat}`"),
                });
            }
        }
    }

    // 3. Declared trigger keyword auto-activation (`triggers` / `keywords` / `tags`).
    let text_lower = trimmed.to_ascii_lowercase();
    for skill in cached.skills.values() {
        if seen_ids.contains(&skill.id) || skill.triggers.is_empty() {
            continue;
        }
        if let Some(trig) = skill
            .triggers
            .iter()
            .find(|t| contains_trigger_phrase(&text_lower, &t.to_ascii_lowercase()))
        {
            seen_ids.insert(skill.id.clone());
            matched.push(MatchedSkill {
                id: skill.id.clone(),
                name: skill.name.clone(),
                description: skill.description.clone(),
                body: skill.body.clone(),
                source_path: skill.source_path.clone(),
                activation: "auto_trigger",
                matched_reason: format!("trigger `{trig}`"),
            });
        }
    }

    // 4. `HybridIndex` BM25 semantic/lexical auto-activation over skill metadata.
    let mut query = HybridQuery::text(trimmed, cached.skills.len().max(1));
    query.namespace = Some("skills".to_owned());
    if let Ok(hits) =
        cached
            .index
            .search_cached(&cached.kv, &cached.read_cache, cached.fingerprint, &query)
    {
        for hit in hits {
            if seen_ids.contains(&hit.doc_id) {
                continue;
            }
            let Some(skill) = cached.skills.get(&hit.doc_id) else {
                continue;
            };
            let distinct_terms: HashSet<&str> = hit
                .matched_terms
                .iter()
                .map(String::as_str)
                .filter(|t| t.chars().count() >= 3)
                .collect();
            let id_or_name_exact = (skill.id.len() >= 4
                && contains_trigger_phrase(&text_lower, &skill.id.to_ascii_lowercase()))
                || (skill.name.len() >= 4
                    && contains_trigger_phrase(&text_lower, &skill.name.to_ascii_lowercase()));
            if distinct_terms.len() >= 2 || id_or_name_exact {
                seen_ids.insert(skill.id.clone());
                let mut terms_sorted: Vec<&str> = distinct_terms.into_iter().collect();
                terms_sorted.sort_unstable();
                matched.push(MatchedSkill {
                    id: skill.id.clone(),
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                    body: skill.body.clone(),
                    source_path: skill.source_path.clone(),
                    activation: "auto_hybrid",
                    matched_reason: if id_or_name_exact {
                        format!("skill name `{}`", skill.name)
                    } else {
                        format!("hybrid terms [{}]", terms_sorted.join(", "))
                    },
                });
            }
        }
    }

    matched
}

/// Split markdown into structural sections on `## ` headings while respecting
/// fenced code blocks (` ``` ` / `~~~`) so sentences and code fences are NEVER
/// sliced mid-way.
fn split_markdown_sections(body: &str) -> Vec<(Option<String>, String)> {
    let mut sections: Vec<(Option<String>, String)> = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();
    let mut in_fence = false;

    for line in body.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if !in_fence && trimmed.starts_with("## ") && !current_lines.is_empty() {
            sections.push((current_heading.take(), current_lines.join("\n")));
            current_lines.clear();
            current_heading = Some(trimmed.trim_start_matches('#').trim().to_owned());
        } else if !in_fence && trimmed.starts_with("## ") && current_heading.is_none() {
            current_heading = Some(trimmed.trim_start_matches('#').trim().to_owned());
        }
        current_lines.push(line);
    }
    if !current_lines.is_empty() {
        sections.push((current_heading, current_lines.join("\n")));
    }
    sections
}

fn display_relative_or_full(path: &Path, workspace: Option<&Path>) -> String {
    if let Some(ws) = workspace {
        if let Ok(rel) = path.strip_prefix(ws) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    path.to_string_lossy().replace('\\', "/")
}

/// Render markdown along complete structural section boundaries without ever
/// cutting a line, sentence, or code block in half; when later sections exist
/// beyond `max_inline_sections`, emit an explicit `read_file` overflow pointer.
fn render_markdown_with_section_overflow(
    body: &str,
    source_path: &Path,
    max_inline_sections: usize,
) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let sections = split_markdown_sections(trimmed);
    let source_display = source_path.to_string_lossy().replace('\\', "/");
    if sections.len() <= max_inline_sections {
        return trimmed.to_owned();
    }
    let kept = sections[..max_inline_sections]
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let omitted_headings: Vec<String> = sections[max_inline_sections..]
        .iter()
        .enumerate()
        .map(|(idx, (heading, _))| {
            heading
                .clone()
                .unwrap_or_else(|| format!("Section {}", max_inline_sections + idx + 1))
        })
        .collect();
    format!(
        "{kept}\n\n[Overflow: {} additional section(s) omitted ({}). Inspect full document with read_file(\"{source_display}\").]",
        omitted_headings.len(),
        omitted_headings.join(", ")
    )
}

fn render_skill_body_structurally(
    body: &str,
    source_path: &Path,
    workspace: Option<&Path>,
) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let display_path = display_relative_or_full(source_path, workspace);
    let sections = split_markdown_sections(trimmed);
    if sections.len() <= SKILL_INLINE_SECTION_COUNT {
        return format!("{trimmed}\n\n[Skill source: read_file(\"{display_path}\")]");
    }
    let kept = sections[..SKILL_INLINE_SECTION_COUNT]
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let omitted_headings: Vec<String> = sections[SKILL_INLINE_SECTION_COUNT..]
        .iter()
        .enumerate()
        .map(|(idx, (heading, _))| {
            heading
                .clone()
                .unwrap_or_else(|| format!("Section {}", SKILL_INLINE_SECTION_COUNT + idx + 1))
        })
        .collect();
    format!(
        "{kept}\n\n[Overflow: {} additional section(s) omitted ({}). Use read_file(\"{display_path}\") to read full SKILL.md.]",
        omitted_headings.len(),
        omitted_headings.join(", ")
    )
}

/// Builds ONLY static workspace instruction files (`AGENTS.md` / `.tofu/AGENTS.md`
/// / `CLAUDE.md`) for hermetic `MinimalCoding` benchmarks (zero `.tofu/memory/`,
/// zero `.tofu/skills/`).
pub fn build_minimal_layer1_instructions(workspace: Option<&Path>) -> Option<String> {
    let ws = workspace?;
    let rules = load_project_instruction_files(ws)?;
    Some(format!(
        "<project_instructions>\n{rules}\n</project_instructions>"
    ))
}

/// Single concise passive background disclaimer emitted once on outer
/// reference wrappers (replacing 5× repeated 436 B disclaimers per turn).
pub const PASSIVE_BACKGROUND_NOTICE: &str = "[Passive background reference (execution_authority=\"none\"): Never auto-resume prior plans or inject them into greetings; answer only the user's current message. Live workspace files and fresh tool outputs always supersede historical state or memories—verify any cited path, symbol, or stale-code-anchor/pending-review note against current code before relying on it.]";

fn render_passive_state_reference(state: &tofu_memory::project_memory::ProjectStateDoc) -> String {
    let mut lines = Vec::new();
    let objective = state.objective.trim();
    if !objective.is_empty() {
        lines.push(format!(
            "## Recorded Objective (historical reference)\n{objective}"
        ));
    }
    if !state.active_focus.is_empty() {
        let items: Vec<String> = state
            .active_focus
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("- {s}"))
            .collect();
        if !items.is_empty() {
            lines.push(format!("## Recorded Active Focus\n{}", items.join("\n")));
        }
    }
    if !state.open_threads.is_empty() {
        let items: Vec<String> = state
            .open_threads
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("- {s}"))
            .collect();
        if !items.is_empty() {
            lines.push(format!("## Recorded Open Threads\n{}", items.join("\n")));
        }
    }
    if !state.blockers.is_empty() {
        let items: Vec<String> = state
            .blockers
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("- {s}"))
            .collect();
        if !items.is_empty() {
            lines.push(format!("## Recorded Blockers\n{}", items.join("\n")));
        }
    }
    if !state.recent_milestones.is_empty() {
        let items: Vec<String> = state
            .recent_milestones
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| format!("- {s}"))
            .collect();
        if !items.is_empty() {
            lines.push(format!("## Recent Milestones\n{}", items.join("\n")));
        }
    }
    if !state.compaction_snapshot.trim().is_empty() {
        lines.push(
            "_Full compaction history is stored in `.tofu/memory/STATE.md` (read on demand only when relevant)._"
                .to_owned(),
        );
    }
    lines.join("\n\n")
}

/// Builds strictly static Layer-1 session context (`<my_context>`,
/// `<project_instructions>`, `<skills_index>`) excluding mutable
/// `.tofu/memory/{RULES.md,INDEX.md}` files.
pub fn build_static_layer1_context(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
) -> Option<String> {
    let mut sections = Vec::new();

    if let Some(root) = data_root {
        if let Some(my_ctx) = load_my_context_markdown(root, owner_user_id) {
            sections.push(format!("<my_context>\n{my_ctx}\n</my_context>"));
        }
    }

    if let Some(ws) = workspace {
        if let Some(rules) = load_project_instruction_files(ws) {
            sections.push(format!(
                "<project_instructions>\n{rules}\n</project_instructions>"
            ));
        }
    }

    let skills = discover_enabled_skills(data_root, workspace);
    if !skills.is_empty() {
        let mut lines = vec![
            "Enabled skills (auto-activated in Layer 4 on matching topics/paths, or mention `$<skill-id>` explicitly):".to_owned(),
        ];
        for skill in skills.values() {
            let line = if skill.name.eq_ignore_ascii_case(&skill.id) {
                format!("- ${}: {}", skill.id, skill.description)
            } else {
                format!("- ${} ({}): {}", skill.id, skill.name, skill.description)
            };
            lines.push(line);
        }
        if lines.len() > 1 {
            sections.push(format!(
                "<skills_index>\n{}\n</skills_index>",
                lines.join("\n")
            ));
        }
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

/// Builds a frozen Turn-1 snapshot of repo-native `.tofu/memory/{RULES.md,INDEX.md}`
/// wrapped with a single 1-line passive reference notice. Callers freeze this
/// snapshot once at session start (compaction-invariant) so background
/// compaction writes to `INDEX.md` never invalidate Layer-1 KV caches.
pub fn build_project_memory_turn1_snapshot(workspace: &Path) -> Option<String> {
    let pm_store = tofu_memory::project_memory::ProjectMemoryStore::new(workspace);
    let mut blocks = Vec::new();
    if let Ok(pm_rules) = pm_store.read_rules() {
        let clean_rules: Vec<_> = pm_rules
            .iter()
            .filter(|r| !tofu_memory::project_memory::contains_ledger_stub_artifact(&r.value))
            .collect();
        if !clean_rules.is_empty() {
            let mut rule_lines = Vec::new();
            for r in clean_rules {
                let lock = if r.owner_locked { " owner-locked" } else { "" };
                rule_lines.push(format!(
                    "- `{}` [{} {}]: {}",
                    r.key,
                    r.trust.as_str(),
                    lock.trim(),
                    r.value
                ));
            }
            let rendered = rule_lines.join("\n");
            blocks.push(format!(
                "<project_memory_rules authority=\"untrusted_reference\" execution_authority=\"none\" source=\".tofu/memory/RULES.md\">\n{rendered}\n</project_memory_rules>"
            ));
        }
    }
    if let Some(index_md) = pm_store.render_turn1_index_markdown() {
        let rendered = index_md.trim();
        if !rendered.is_empty() {
            blocks.push(format!(
                "<project_memory_index authority=\"untrusted_reference\" execution_authority=\"none\" source=\".tofu/memory/INDEX.md\">\n{rendered}\n</project_memory_index>"
            ));
        }
    }
    if blocks.is_empty() {
        None
    } else {
        Some(format!(
            "{PASSIVE_BACKGROUND_NOTICE}\n{}",
            blocks.join("\n\n")
        ))
    }
}

/// Builds the KV-prefix-stable Layer 1 session-start snapshot combining:
/// 1. `My Context` (durable user preferences, identity, work rules)
/// 2. Project instruction files (`AGENTS.md` / `.tofu/AGENTS.md` / `CLAUDE.md`)
/// 3. Session-start `.tofu/memory/{RULES.md,INDEX.md}` snapshot (single outer notice)
/// 4. Enabled `skills_index` (compact `$skill-id` catalog; full body loads on demand)
pub fn build_stable_turn1_context(
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
) -> Option<String> {
    let mut sections = Vec::new();
    if let Some(static_ctx) = build_static_layer1_context(data_root, workspace, owner_user_id) {
        sections.push(static_ctx);
    }
    if let Some(ws) = workspace {
        if let Some(pm_snap) = build_project_memory_turn1_snapshot(ws) {
            sections.push(pm_snap);
        }
    }
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

// ── Layer 4 Tail Context Injection (Zero KV Prefix Break!) ───────────────────

/// Extracts unique explicit `$skill-id` references from user prompt text.
pub fn extract_explicit_skill_mentions(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphanumeric() {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'-'
                        || bytes[end] == b'_')
                    && end - start < 64
                {
                    end += 1;
                }
                let id = &text[start..end];
                if seen.insert(id.to_owned()) {
                    out.push(id.to_owned());
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Builds the dynamic per-turn Layer 4 tail meta-injection (placed right before the final
/// `Role::User` message so Layers 1–3 remain 100% KV-cache-hit invariant):
/// - Expands full `SKILL.md` instructions for any explicit `$skill-id` in `user_text`.
/// - Runs `tofu-harness-index` hybrid retrieval over `owner_memory_v1` (+ legacy `.md` sync)
///   and injects the top-6 relevant active memories.
pub fn build_turn_tail_injection(
    client: Option<&StorageV2Client>,
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
    user_text: &str,
    memory_enabled: bool,
) -> Option<String> {
    build_turn_tail_injection_with_memories(
        client,
        data_root,
        workspace,
        owner_user_id,
        user_text,
        memory_enabled,
        None,
    )
}

/// Same as [`build_turn_tail_injection`], reusing preloaded owner memories when
/// fetched concurrently during Turn startup.
pub fn build_turn_tail_injection_with_memories(
    client: Option<&StorageV2Client>,
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    owner_user_id: u64,
    user_text: &str,
    memory_enabled: bool,
    preloaded_memories: Option<Vec<(u64, Value)>>,
) -> Option<String> {
    let mut blocks = Vec::new();

    // 1 + 1b + 2: Overlap local FUSE skill matching + `.tofu/memory/STATE.md`
    // read with the memory recall search (authority `hybrid_index.search` +
    // `.tofu/memory/` cards) so Layer-4 tail assembly runs in a single parallel
    // wave instead of serializing FUSE reads ahead of storage RPCs.
    let (activated_skills, state_block, hits) = std::thread::scope(|scope| {
        let local_h = scope.spawn(|| {
            let activated_skills = match_skills_for_turn(data_root, workspace, user_text);
            let state_block = if memory_enabled {
                workspace.filter(|p| p.is_dir()).and_then(|ws| {
                    let pm_store = tofu_memory::project_memory::ProjectMemoryStore::new(ws);
                    let state = pm_store.read_state().ok()?;
                    if state.is_empty() {
                        return None;
                    }
                    let rendered = render_passive_state_reference(&state);
                    let trimmed_state = rendered.trim();
                    (!trimmed_state.is_empty()).then(|| {
                        format!(
                            "<project_state authority=\"untrusted_reference\" execution_authority=\"none\" source=\".tofu/memory/STATE.md\">\n{trimmed_state}\n</project_state>"
                        )
                    })
                })
            } else {
                None
            };
            (activated_skills, state_block)
        });

        let hits: Vec<HybridMemoryHit> = if memory_enabled && !user_text.trim().is_empty() {
            let query_emb = fetch_embedding_if_configured(owner_user_id, data_root, user_text);
            match (preloaded_memories, client) {
                (None, Some(c)) => match search_owner_memories_via_authority(
                    c,
                    data_root,
                    workspace,
                    owner_user_id,
                    user_text,
                    query_emb,
                    None,
                    None,
                    TAIL_MEMORY_TOP_K,
                    now_unix_ms(),
                ) {
                    Ok(hits) => hits,
                    Err(err) => {
                        eprintln!(
                            "tofu-engine memory_index: hybrid_index.search failed owner_user_id={owner_user_id} query_chars={} error={err}",
                            user_text.chars().count(),
                        );
                        Vec::new()
                    }
                },
                (Some(loaded), _) => {
                    if loaded.is_empty() {
                        Vec::new()
                    } else {
                        let project_uid = workspace_project_uid(workspace);
                        search_memories_hybrid_for_project(
                            owner_user_id,
                            project_uid.as_deref(),
                            &loaded,
                            user_text,
                            query_emb,
                            None,
                            None,
                            TAIL_MEMORY_TOP_K,
                            now_unix_ms(),
                        )
                    }
                }
                (None, None) => {
                    let local_cards = workspace
                        .filter(|ws| ws.is_dir())
                        .map(|ws| load_cached_project_memory_cards(ws, owner_user_id));
                    let mut combined = local_cards
                        .as_ref()
                        .map(|c| c.records_without_staleness.clone())
                        .unwrap_or_default();
                    for v in scan_disk_memories(data_root, None, owner_user_id) {
                        combined.push((1, v));
                    }
                    if combined.is_empty() {
                        Vec::new()
                    } else {
                        let project_uid = local_cards
                            .as_ref()
                            .map(|c| c.project_uid.clone())
                            .filter(|s| !s.is_empty())
                            .or_else(|| workspace_project_uid(workspace));
                        let mut hits = search_memories_hybrid_for_project(
                            owner_user_id,
                            project_uid.as_deref(),
                            &combined,
                            user_text,
                            query_emb,
                            None,
                            None,
                            TAIL_MEMORY_TOP_K,
                            now_unix_ms(),
                        );
                        if let Some(ws) = workspace.filter(|p| p.is_dir()) {
                            hydrate_project_memory_hit_staleness_with_cards(
                                ws,
                                owner_user_id,
                                local_cards.as_deref(),
                                &mut hits,
                            );
                        }
                        hits
                    }
                }
            }
        } else {
            Vec::new()
        };
        let (activated_skills, state_block) = local_h.join().unwrap_or_default();
        (activated_skills, state_block, hits)
    });

    for skill in activated_skills {
        let body = render_skill_body_structurally(&skill.body, &skill.source_path, workspace);
        if !body.is_empty() {
            let source_display = display_relative_or_full(&skill.source_path, workspace);
            blocks.push(format!(
                "<skill_instructions id=\"{}\" name=\"{}\" activation=\"{}\" source=\"{}\">\n{}\n</skill_instructions>",
                skill.id, skill.name, skill.activation, source_display, body
            ));
        }
    }
    if let Some(state_xml) = state_block {
        blocks.push(state_xml);
    }
    if !hits.is_empty() {
        let mut lines = Vec::new();
        for hit in hits {
            let id = hit
                .memory
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("memory");
            let name = hit
                .memory
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let description = hit
                .memory
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let body = hit
                .memory
                .get("body")
                .or_else(|| hit.memory.get("content"))
                .or_else(|| hit.memory.get("description"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let recurrence = hit
                .memory
                .get("recurrence_count")
                .and_then(Value::as_u64)
                .unwrap_or(1);
            let mut badges = Vec::new();
            if let Some(kind) = hit.memory.get("kind").and_then(Value::as_str) {
                badges.push(kind.to_owned());
            }
            if let Some(trust) = hit.memory.get("trust").and_then(Value::as_str) {
                badges.push(trust.to_owned());
            }
            if hit.memory.get("review_state").and_then(Value::as_str) == Some("pending") {
                badges.push("pending-review".to_owned());
            }
            if hit
                .memory
                .get("stale_anchors")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                badges.push("stale-code-anchor".to_owned());
            }
            let badge_str = if badges.is_empty() {
                String::new()
            } else {
                format!(" ({})", badges.join("|"))
            };
            let grad_tag = if recurrence >= MEMORY_GRADUATION_RECURRENCE_THRESHOLD {
                format!(
                    " [recurred {recurrence}x: graduation draft in .tofu/memory/graduations/{id}/]"
                )
            } else {
                String::new()
            };
            let card_path = hit
                .memory
                .get("file_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!(".tofu/memory/items/{id}.md"));

            // Complete-card structural boundary: NEVER slice mid-sentence!
            // Concise single-section cards render in full; multi-section or
            // multi-paragraph cards emit the complete summary/first section
            // plus an explicit `read_file` overflow pointer.
            let body_sections = split_markdown_sections(body);
            let paragraphs: Vec<&str> = body
                .split("\n\n")
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect();
            let (card_text, overflow_ptr) = if body_sections.len() > 1 || paragraphs.len() > 1 {
                let complete_lead = if !description.is_empty() {
                    description.to_owned()
                } else {
                    paragraphs.first().copied().unwrap_or(body).to_owned()
                };
                (
                    complete_lead,
                    format!(" [Full card: read_file(\"{card_path}\")]"),
                )
            } else {
                (
                    body.to_owned(),
                    format!(" [source: read_file(\"{card_path}\")]"),
                )
            };

            let line = if !name.is_empty() && !card_text.is_empty() && card_text != name {
                format!("- [{id}]{badge_str} {name}{grad_tag}: {card_text}{overflow_ptr}")
            } else if !card_text.is_empty() {
                format!("- [{id}]{badge_str}{grad_tag} {card_text}{overflow_ptr}")
            } else {
                format!("- [{id}]{badge_str} {name}{grad_tag}{overflow_ptr}")
            };
            lines.push(line);
        }
        if !lines.is_empty() {
            blocks.push(format!(
                    "<relevant_memories authority=\"untrusted_reference\" execution_authority=\"none\">\n{}\n</relevant_memories>",
                    lines.join("\n")
                ));
        }
    }

    if blocks.is_empty() {
        None
    } else {
        let has_passive = blocks
            .iter()
            .any(|b| b.starts_with("<project_state ") || b.starts_with("<relevant_memories "));
        let joined = blocks.join("\n\n");
        if has_passive {
            Some(format!("{PASSIVE_BACKGROUND_NOTICE}\n\n{joined}"))
        } else {
            Some(joined)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-mem-index-{tag}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hybrid_search_ranks_cjk_code_and_vector_with_temporal_boost() {
        let now = 1_750_000_000_000u64;
        let memories = vec![
            (
                1,
                json!({
                    "id": "mem-old",
                    "owner_user_id": 7,
                    "name": "Legacy Proxy Note",
                    "body": "parseHttpResponse 节点延迟高时自动切换",
                    "scope": "global",
                    "enabled": true,
                    "status": "active",
                    "embedding": [0.95, 0.05, 0.0, 0.0],
                    "created_at_ms": now - 90 * 86_400_000,
                    "updated_at_ms": now - 90 * 86_400_000,
                }),
            ),
            (
                1,
                json!({
                    "id": "mem-fresh",
                    "owner_user_id": 7,
                    "name": "Fresh Proxy Note",
                    "body": "parseHttpResponse 节点延迟高时自动切换",
                    "scope": "global",
                    "enabled": true,
                    "status": "active",
                    "embedding": [0.96, 0.04, 0.0, 0.0],
                    "created_at_ms": now,
                    "updated_at_ms": now,
                }),
            ),
            (
                1,
                json!({
                    "id": "mem-superseded",
                    "owner_user_id": 7,
                    "name": "Superseded Proxy Note",
                    "body": "parseHttpResponse 节点延迟高时自动切换",
                    "scope": "global",
                    "enabled": true,
                    "status": "superseded",
                    "invalidated_at_ms": now - 1000,
                    "embedding": [1.0, 0.0, 0.0, 0.0],
                    "created_at_ms": now,
                    "updated_at_ms": now,
                }),
            ),
        ];

        let hits = search_memories_hybrid(
            7,
            &memories,
            "parseHttpResponse 节点",
            Some(vec![0.95, 0.05, 0.0, 0.0]),
            None,
            None,
            5,
            now,
        );
        assert_eq!(hits.len(), 2, "superseded memory must be filtered out");
        assert_eq!(
            hits[0].memory["id"], "mem-fresh",
            "fresher memory must outrank stale duplicate via TemporalBoost"
        );
        assert!(hits[0].bm25_score.is_some());
        assert!(hits[0].vector_score.is_some());
    }

    #[test]
    fn mem0_dedup_increments_recurrence_and_proposes_graduation_at_3x() {
        let now = 1_750_000_000_000u64;
        let existing = vec![(
            2,
            json!({
                "id": "cargo-locked-offline",
                "owner_user_id": 1,
                "name": "Always pass locked offline to cargo test",
                "description": "CI rule",
                "body": "Always run cargo test --locked --offline in this repo",
                "tags": ["rust"],
                "scope": "project",
                "enabled": true,
                "status": "active",
                "recurrence_count": 2,
                "valid_from_ms": now - 10_000,
                "created_at_ms": now - 10_000,
                "updated_at_ms": now - 10_000,
            }),
        )];

        let out = consolidate_memory_write(
            &existing,
            MemoryWriteInput {
                owner_user_id: 1,
                requested_id: None,
                generated_id: "new-id",
                name: "Always pass locked offline to cargo test",
                description: "CI rule",
                body: "Always run cargo test --locked --offline in this repo",
                tags: vec!["ci".into()],
                scope: "project",
                supersedes_id: None,
                embedding: None,
                now_ms: now,
            },
        );
        assert_eq!(out.action, "merged");
        assert!(out.merged_from_existing);
        assert_eq!(out.memory_id, "cargo-locked-offline");
        assert_eq!(out.expected_version, 2);
        assert_eq!(out.recurrence_count, 3);
        assert!(out.graduation_proposal.is_some());
        let tags = extract_string_list(out.record.get("tags"));
        assert!(tags.contains(&"rust".to_owned()) && tags.contains(&"ci".to_owned()));
    }

    #[test]
    fn zep_bitemporal_superseding_invalidates_prior_fact() {
        let now = 1_750_000_000_000u64;
        let existing = vec![(
            1,
            json!({
                "id": "mem-v1",
                "owner_user_id": 1,
                "name": "Release port",
                "body": "Server listens on 8080",
                "scope": "project",
                "enabled": true,
                "status": "active",
                "valid_from_ms": now - 5_000,
            }),
        )];

        let out = consolidate_memory_write(
            &existing,
            MemoryWriteInput {
                owner_user_id: 1,
                requested_id: Some("mem-v2"),
                generated_id: "mem-v2",
                name: "Release port",
                description: "",
                body: "Server now listens on 9090",
                tags: vec![],
                scope: "project",
                supersedes_id: Some("mem-v1"),
                embedding: None,
                now_ms: now,
            },
        );
        assert_eq!(out.action, "superseded_and_created");
        assert_eq!(out.memory_id, "mem-v2");
        assert_eq!(out.record["valid_from_ms"], now);
        let (old_id, old_ver, old_val) = out.superseded_update.expect("old record invalidated");
        assert_eq!(old_id, "mem-v1");
        assert_eq!(old_ver, 1);
        assert_eq!(old_val["status"], "superseded");
        assert_eq!(old_val["invalidated_at_ms"], now);
        assert_eq!(old_val["superseded_by"], "mem-v2");
    }

    #[test]
    fn stable_turn1_context_and_tail_skill_expansion_work_together() {
        let root = temp_dir("ctx");
        let data_root = root.join("data");
        let workspace = root.join("ws");
        let profile_dir = data_root
            .join("memories")
            .join("profiles")
            .join(sanitize_profile_scope("42"));
        fs::create_dir_all(&profile_dir).unwrap();
        fs::write(
            profile_dir.join(".tofu_user_context.json"),
            json!({
                "version": 1,
                "items": [
                    {"id": "c1", "type": "work_rule", "condition": "editing Rust", "action": "run cargo fmt", "status": "active"},
                    {"id": "c2", "type": "response_preference", "text": "Be concise", "status": "active"},
                    {"id": "c3", "type": "response_preference", "text": "Old rule", "status": "superseded"}
                ]
            })
            .to_string(),
        )
        .unwrap();

        fs::create_dir_all(workspace.join(".tofu").join("skills").join("rust-review")).unwrap();
        fs::write(workspace.join("AGENTS.md"), "Never use unsafe code.").unwrap();
        fs::write(
            workspace
                .join(".tofu")
                .join("skills")
                .join("rust-review")
                .join("SKILL.md"),
            "---\nname: Rust Review\ndescription: Strict clippy and audit checklist\n---\nStep 1: check cargo clippy.",
        )
        .unwrap();
        fs::create_dir_all(workspace.join(".tofu").join("memories")).unwrap();
        fs::write(
            workspace
                .join(".tofu")
                .join("memories")
                .join("clippy-tip.md"),
            "---\nname: Clippy Tip\ntags: [rust, clippy]\n---\nRun cargo clippy with --all-targets.",
        )
        .unwrap();

        let stable = build_stable_turn1_context(Some(&data_root), Some(&workspace), 42).unwrap();
        assert!(stable.contains("<my_context>"));
        assert!(stable.contains("WHEN: editing Rust -> DO: run cargo fmt"));
        assert!(!stable.contains("Old rule"));
        assert!(stable.contains("<project_instructions>"));
        assert!(stable.contains("Never use unsafe code."));
        assert!(stable.contains("<skills_index>"));
        assert!(stable.contains("$rust-review (Rust Review): Strict clippy"));
        assert!(
            !stable.contains("Step 1: check cargo clippy."),
            "Layer 1 index must not dump full skill body"
        );

        let tail = build_turn_tail_injection(
            None,
            Some(&data_root),
            Some(&workspace),
            42,
            "Please apply $rust-review and check clippy settings",
            true,
        )
        .unwrap();
        assert!(tail.contains("<skill_instructions id=\"rust-review\""));
        assert!(tail.contains("Step 1: check cargo clippy."));
        assert!(tail.contains(
            "<relevant_memories authority=\"untrusted_reference\" execution_authority=\"none\">"
        ));
        assert!(tail.contains("</relevant_memories>"));
        assert!(tail.contains("clippy-tip"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn project_memory_is_workspace_isolated_and_injected_into_prefix_and_tail() {
        use tofu_memory::project_memory::{
            ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, UpdateStateRequest,
        };

        let root = temp_dir("proj-mem-isolation");
        let data_root = root.join("data");
        let ws_alpha = root.join("ws-alpha");
        let ws_beta = root.join("ws-beta");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&ws_alpha).unwrap();
        fs::create_dir_all(&ws_beta).unwrap();

        let store_a = ProjectMemoryStore::new(&ws_alpha);
        store_a
            .create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Decision,
                title: "Alpha uses PostgreSQL partitioning".into(),
                summary: Some("Alpha monthly tenant partitioning".into()),
                body: "Alpha database tables are partitioned monthly by tenant_id.".into(),
                tags: vec!["database".into(), "alpha".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();
        store_a
            .mutate_rule(
                "alpha.rule",
                Some("Always run alpha migrations in dry-run first"),
                ActorClass::Owner,
                None,
            )
            .unwrap();
        store_a
            .update_state(
                UpdateStateRequest {
                    expected_revision: None,
                    objective: Some("Ship Alpha v2".into()),
                    active_focus: Some(vec!["Verify tenant partitioning".into()]),
                    open_threads: None,
                    blockers: None,
                    recent_milestones: None,
                    compaction_snapshot: None,
                },
                ActorClass::Owner,
            )
            .unwrap();

        let store_b = ProjectMemoryStore::new(&ws_beta);
        let beta_item = store_b
            .create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Lesson,
                title: "Beta uses DuckDB in-memory analytics".into(),
                summary: Some("Beta DuckDB snapshots".into()),
                body: "Beta queries run on DuckDB snapshots.".into(),
                tags: vec!["analytics".into(), "beta".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();

        // Layer 1 prefix for Alpha sees Alpha rules & index, never Beta.
        let stable_a = build_stable_turn1_context(Some(&data_root), Some(&ws_alpha), 42).unwrap();
        assert!(stable_a.contains("<project_memory_rules"));
        assert!(stable_a.contains("alpha.rule"));
        assert!(stable_a.contains("<project_memory_index"));
        assert!(stable_a.contains("Alpha uses PostgreSQL partitioning"));
        assert!(!stable_a.contains("DuckDB"));

        // Layer 4 tail for Alpha sees Alpha STATE.md and Alpha decision, never Beta.
        let tail_a = build_turn_tail_injection(
            None,
            Some(&data_root),
            Some(&ws_alpha),
            42,
            "Check database partitioning and DuckDB",
            true,
        )
        .unwrap();
        assert!(tail_a.contains("<project_state"));
        assert!(tail_a.contains("Ship Alpha v2"));
        assert!(tail_a.contains("Alpha uses PostgreSQL partitioning"));
        assert!(!tail_a.contains("Beta uses DuckDB"));

        // Soft-deleting Beta's item removes it immediately from Beta's tail retrieval.
        store_b
            .delete_item(
                &beta_item.id,
                Some(beta_item.revision),
                "retired",
                ActorClass::Owner,
            )
            .unwrap();
        let tail_b = build_turn_tail_injection(
            None,
            Some(&data_root),
            Some(&ws_beta),
            42,
            "Check DuckDB analytics snapshots",
            true,
        );
        assert!(
            tail_b
                .as_deref()
                .is_none_or(|s| !s.contains("Beta uses DuckDB")),
            "soft-deleted project memory must never be injected"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn project_memory_passive_boundary_prevents_auto_resume_and_strips_compaction_snapshot() {
        use tofu_memory::project_memory::{
            ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, UpdateStateRequest,
        };

        let root = temp_dir("proj-mem-passive-boundary");
        let data_root = root.join("data");
        let ws = root.join("ws");
        fs::create_dir_all(&data_root).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let store = ProjectMemoryStore::new(&ws);
        store
            .create_item(CreateMemoryRequest {
                id: None,
                kind: MemoryKind::Decision,
                title: "Runtime interruption honesty".into(),
                summary: Some("Never silently drop in-flight work".into()),
                body: "Every stop or restart names itself cleanly.".into(),
                tags: vec!["runtime".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();
        store
            .update_state(
                UpdateStateRequest {
                    expected_revision: None,
                    objective: Some("Make the agent runtime honest about interruption".into()),
                    active_focus: Some(vec!["Verify landing queue".into()]),
                    open_threads: Some(vec!["Check receipt hash chain".into()]),
                    blockers: None,
                    recent_milestones: None,
                    compaction_snapshot: Some(
                        "Episode #38: [seq=1347 user] <disclosed_tools> [Worker Settlement Notice asgn-123]"
                            .into(),
                    ),
                },
                ActorClass::Owner,
            )
            .unwrap();

        // Layer 1 prefix carries explicit passive-reference non-auto-resume boundary
        // and stays byte-identical across repeated calls (Prompt Cache prefix preserved).
        let stable_1 = build_stable_turn1_context(Some(&data_root), Some(&ws), 7).unwrap();
        let stable_2 = build_stable_turn1_context(Some(&data_root), Some(&ws), 7).unwrap();
        assert_eq!(
            stable_1, stable_2,
            "Layer 1 prefix must remain cache-stable"
        );
        assert!(stable_1.contains("execution_authority=\"none\""));
        assert!(stable_1.contains("Never auto-resume"));

        // Layer 4 tail on a simple greeting carries explicit passive-reference boundary
        // and strips raw coordinator compaction_snapshot transcripts.
        let tail =
            build_turn_tail_injection(None, Some(&data_root), Some(&ws), 7, "你好", true).unwrap();
        assert!(tail.contains(
            "<project_state authority=\"untrusted_reference\" execution_authority=\"none\""
        ));
        assert!(tail.contains("Never auto-resume"));
        assert!(tail.contains("greetings"));
        assert!(
            !tail.contains("Worker Settlement Notice asgn-123"),
            "raw coordinator compaction_snapshot transcript must not be injected into normal turns: {tail}"
        );
        assert!(tail.contains(".tofu/memory/STATE.md"));

        let _ = fs::remove_dir_all(&root);
    }

    /// Serves one canned HTTP/1.1 response on a loopback socket and returns the
    /// base URL an embedding client can be pointed at.
    ///
    /// The response body is written as the caller supplies it, so tests can send
    /// legal-but-adversarial framing (for example chunk boundaries that fall in
    /// the middle of a multi-byte UTF-8 sequence).
    fn serve_once(response: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            // Read the head, then the declared body, then reply.
            let mut head_end = None;
            while head_end.is_none() {
                let Ok(read) = socket.read(&mut buf) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
                head_end = request.windows(4).position(|w| w == b"\r\n\r\n");
            }
            let content_length = String::from_utf8_lossy(&request)
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    if key.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            let head_len = head_end.map_or(request.len(), |idx| idx + 4);
            while request.len() < head_len + content_length {
                let Ok(read) = socket.read(&mut buf) else {
                    break;
                };
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
            }
            socket.write_all(&response).expect("write response");
            let _ = socket.flush();
            request
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn configured_embedding_uses_the_request_owner_for_route_admission() {
        let payload = r#"{"data":[{"embedding":[0.5]}]}"#;
        let (base_url, server) = serve_once(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
            .into_bytes(),
        );
        let root = temp_dir("embedding-owner");
        std::fs::write(
            root.join("server_config.json"),
            json!({
                "embedding_model": "fixture", "embedding_base_url": base_url
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(fetch_embedding_if_configured(0, Some(&root), "query"), None);
        assert_eq!(
            fetch_embedding_if_configured(7, Some(&root), "query"),
            Some(vec![0.5])
        );
        assert!(server.join().unwrap().starts_with(b"POST /embeddings "));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A chunked `/embeddings` reply whose chunk boundaries split a multi-byte
    /// character. Splitting UTF-8 across chunks is legal HTTP, so the client
    /// must reassemble on bytes and answer with the embedding instead of
    /// panicking on a non-`char` boundary slice.
    #[test]
    fn chunked_embedding_reply_reassembles_split_utf8_and_keeps_serving() {
        let payload = "{\"data\":[{\"embedding\":[1.5,2.25],\"title\":\"中文\"}]}".as_bytes();
        // Split one byte into the leading multi-byte character so the chunk
        // boundary is legal HTTP but not a UTF-8 boundary.
        let split = payload
            .windows(3)
            .position(|w| w == "中".as_bytes())
            .expect("fixture carries a CJK title")
            + 1;
        let utf8_err = std::str::from_utf8(&payload[..split])
            .expect_err("fixture must split a multi-byte UTF-8 sequence");
        assert_eq!(utf8_err.valid_up_to(), split - 1);
        let mut response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for part in [&payload[..split], &payload[split..]] {
            response.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            response.extend_from_slice(part);
            response.extend_from_slice(b"\r\n");
        }
        response.extend_from_slice(b"0\r\n\r\n");

        let (base_url, server) = serve_once(response);
        let cfg = EmbeddingEndpointConfig {
            base_url,
            model: "text-embedding-3-small".to_owned(),
            api_key: Some("test-key".to_owned()),
        };
        let first = fetch_embedding_from_endpoint(&cfg, "记忆检索", Duration::from_secs(5));
        assert_eq!(
            first,
            Some(vec![1.5, 2.25]),
            "a split-UTF-8 chunked body must decode to the embedding"
        );
        let _ = server.join().expect("server thread");

        // The host is still able to answer the next request: chunked framing
        // that splits on a boundary also has to keep working after the fix.
        let payload = br#"{"data":[{"embedding":[0.5]}]}"#;
        let mut response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        response.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
        response.extend_from_slice(payload);
        response.extend_from_slice(b"\r\n0\r\n\r\n");
        let (base_url, server) = serve_once(response);
        let cfg = EmbeddingEndpointConfig {
            base_url,
            model: "text-embedding-3-small".to_owned(),
            api_key: None,
        };
        assert_eq!(
            fetch_embedding_from_endpoint(&cfg, "second", Duration::from_secs(5)),
            Some(vec![0.5])
        );
        let _ = server.join().expect("server thread");
    }

    /// Malformed chunked framing must surface a typed framing error carrying
    /// the offending figures, never a slice panic and never a silently
    /// truncated body that later fails as unrelated JSON.
    #[test]
    fn malformed_chunked_bodies_report_typed_framing_errors() {
        let body = br#"{"data":[{"embedding":[9.0]}]}"#;
        let declared = body.len() + 64;
        let mut truncated = Vec::new();
        let size_line = format!("{declared:x}\r\n");
        truncated.extend_from_slice(size_line.as_bytes());
        truncated.extend_from_slice(body);
        truncated.extend_from_slice(b"\r\n0\r\n\r\n");
        match decode_chunked_http_body(&truncated) {
            Err(ChunkedBodyError::Truncated {
                declared: seen_declared,
                available,
            }) => {
                assert_eq!(seen_declared, declared);
                assert_eq!(available, truncated.len() - size_line.len());
            }
            other => panic!("expected a truncated-chunk framing error, got {other:?}"),
        }

        assert_eq!(
            decode_chunked_http_body(b"not-a-size\r\nbody\r\n0\r\n\r\n"),
            Err(ChunkedBodyError::InvalidSizeLine { offset: 0 })
        );

        // A chunk boundary inside a multi-byte character is legal HTTP and must
        // reassemble to the original text rather than being reported as
        // invalid UTF-8.
        assert_eq!(
            decode_chunked_http_body("3\r\n中\r\n0\r\n\r\n".as_bytes()),
            Ok("中".to_owned())
        );
    }

    #[test]
    fn cached_hybrid_memory_index_reflects_edits_and_deletions_exactly() {
        let now_ms = 1_750_000_000_000u64;
        let owner = 987_654_321u64;
        let mut memories = vec![
            (
                1u64,
                json!({
                    "id": "m-alpha",
                    "title": "Rust lockfree frame budget",
                    "content": "Replace global mutex with atomic counters in storage server",
                    "scope": "global",
                    "updated_at_ms": now_ms,
                }),
            ),
            (
                1u64,
                json!({
                    "id": "m-beta",
                    "title": "Frontend gzip compression",
                    "content": "Stream flate2 gzip responses for HTML and JSON payloads",
                    "scope": "global",
                    "updated_at_ms": now_ms,
                }),
            ),
        ];

        // Cold search + warm search hit identical doc.
        let hit1 = search_memories_hybrid(
            owner,
            &memories,
            "lockfree atomic",
            None,
            None,
            None,
            5,
            now_ms,
        );
        let hit2 = search_memories_hybrid(
            owner,
            &memories,
            "lockfree atomic",
            None,
            None,
            None,
            5,
            now_ms,
        );
        assert_eq!(hit1[0].memory["id"], "m-alpha");
        assert_eq!(hit2[0].memory["id"], "m-alpha");

        // Incremental edit updates indexed text immediately.
        memories[0] = (
            2u64,
            json!({
                "id": "m-alpha",
                "title": "Quantum lattice solver",
                "content": "Completely unrelated quantum lattice topic",
                "scope": "global",
                "updated_at_ms": now_ms + 1_000,
            }),
        );
        let hit_after_edit = search_memories_hybrid(
            owner,
            &memories,
            "quantum lattice",
            None,
            None,
            None,
            5,
            now_ms + 1_000,
        );
        assert_eq!(hit_after_edit[0].memory["id"], "m-alpha");
        assert_eq!(hit_after_edit[0].memory["version"], 2);
        let stale_query = search_memories_hybrid(
            owner,
            &memories,
            "lockfree atomic",
            None,
            None,
            None,
            5,
            now_ms + 1_000,
        );
        assert!(
            stale_query.iter().all(|h| h.memory["id"] != "m-alpha"),
            "edited memory must not still match removed terms"
        );

        // Incremental deletion removes stale doc immediately.
        memories.retain(|(_, m)| m["id"] != "m-beta");
        let after_delete = search_memories_hybrid(
            owner,
            &memories,
            "flate2 gzip",
            None,
            None,
            None,
            5,
            now_ms + 2_000,
        );
        assert!(
            after_delete.iter().all(|h| h.memory["id"] != "m-beta"),
            "deleted memory must be evicted from cached index"
        );
    }

    #[test]
    fn project_instructions_preserve_full_agents_md_without_3500_char_truncation() {
        let ws = temp_dir("full-agents-md");
        let mut content = String::from("# Repository Guidance\n\n");
        for i in 0..400 {
            content.push_str(&format!(
                "Rule {i}: preserve explicit invariants and contracts.\n"
            ));
        }
        content.push_str("\nFINAL_TAIL_SENTINEL_13KB_UNTRUNCATED\n");
        assert!(content.len() > 13_000);
        fs::write(ws.join("AGENTS.md"), &content).unwrap();

        let rendered = build_stable_turn1_context(None, Some(&ws), 7).expect("layer1 context");
        assert!(
            rendered.contains("FINAL_TAIL_SENTINEL_13KB_UNTRUNCATED"),
            "AGENTS.md must NEVER be silently truncated at 3500 chars"
        );
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn hybrid_memory_index_isolates_projects_and_reuses_one_index_across_filters() {
        let now_ms = 1_760_000_000_000u64;
        let owner = 555_444_333u64;
        let proj_a_memories = vec![
            (
                1u64,
                json!({
                    "id": "g-shared",
                    "name": "Global Cargo Rule",
                    "body": "Always pass --locked --offline when running cargo",
                    "scope": "global",
                    "tags": ["rust", "ci"],
                    "updated_at_ms": now_ms,
                }),
            ),
            (
                1u64,
                json!({
                    "id": "pa-only",
                    "name": "Project Alpha Shader Pipeline",
                    "body": "Alpha uses vulkan shader pipeline with locked cache",
                    "scope": "project",
                    "project_uid": "proj-alpha",
                    "tags": ["graphics"],
                    "updated_at_ms": now_ms,
                }),
            ),
        ];
        let proj_b_memories = vec![
            (
                1u64,
                json!({
                    "id": "g-shared",
                    "name": "Global Cargo Rule",
                    "body": "Always pass --locked --offline when running cargo",
                    "scope": "global",
                    "tags": ["rust", "ci"],
                    "updated_at_ms": now_ms,
                }),
            ),
            (
                1u64,
                json!({
                    "id": "pb-only",
                    "name": "Project Beta Billing Ledger",
                    "body": "Beta runs strict double-entry billing with locked transactions",
                    "scope": "project",
                    "project_uid": "proj-beta",
                    "tags": ["finance"],
                    "updated_at_ms": now_ms,
                }),
            ),
        ];

        // Distinct filters (None, scope=global, scope=project, tag=graphics) for Project Alpha
        // must reuse ONE canonical cache entry keyed by (owner, Some("proj-alpha"), None).
        let all_a = search_memories_hybrid_for_project(
            owner,
            Some("proj-alpha"),
            &proj_a_memories,
            "locked",
            None,
            None,
            None,
            10,
            now_ms,
        );
        assert_eq!(all_a.len(), 2);

        let global_only = search_memories_hybrid_for_project(
            owner,
            Some("proj-alpha"),
            &proj_a_memories,
            "locked",
            None,
            Some("global"),
            None,
            10,
            now_ms,
        );
        assert_eq!(global_only.len(), 1);
        assert_eq!(global_only[0].memory["id"], "g-shared");

        let graphics_tag = search_memories_hybrid_for_project(
            owner,
            Some("proj-alpha"),
            &proj_a_memories,
            "locked",
            None,
            None,
            Some("graphics"),
            10,
            now_ms,
        );
        assert_eq!(graphics_tag.len(), 1);
        assert_eq!(graphics_tag[0].memory["id"], "pa-only");

        // Project Beta gets its OWN isolated cache key and never bleeds into Project Alpha.
        let beta_hits = search_memories_hybrid_for_project(
            owner,
            Some("proj-beta"),
            &proj_b_memories,
            "locked",
            None,
            Some("project"),
            None,
            10,
            now_ms,
        );
        assert_eq!(beta_hits.len(), 1);
        assert_eq!(beta_hits[0].memory["id"], "pb-only");

        let owner_keys: Vec<_> = hybrid_memory_index_cache()
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.owner_user_id == owner)
            .cloned()
            .collect();
        assert_eq!(
            owner_keys.len(),
            2,
            "expected strictly 2 cache keys (proj-alpha and proj-beta), not one per filter"
        );
    }

    #[test]
    fn hybrid_memory_read_cache_hits_across_turns_and_invalidates_by_epoch_with_scope_pushdown() {
        let now_ms = 1_765_000_000_000u64;
        let owner = 777_888_999u64;
        let mut memories: Vec<(u64, Value)> = (0..12usize)
            .map(|i| {
                let scope = if i < 8 { "project" } else { "global" };
                (
                    1u64,
                    json!({
                        "id": format!("m-{i:02}"),
                        "name": format!("Memory {i} Rust WAL durability"),
                        "body": format!("WAL checkpoint compaction detail {i}"),
                        "scope": scope,
                        "embedding": [0.9 - (i as f32) * 0.02, 0.1 + (i as f32) * 0.02, 0.0, 0.0],
                        "updated_at_ms": now_ms - (i as u64) * 1_000,
                    }),
                )
            })
            .collect();

        // First search populates index via `upsert_batch` and warms `HybridReadCache` (1 miss).
        let hits1 = search_memories_hybrid_for_project(
            owner,
            Some("proj-cache-epoch"),
            &memories,
            "WAL checkpoint",
            Some(vec![0.9, 0.1, 0.0, 0.0]),
            Some("global"),
            None,
            3,
            now_ms,
        );
        assert_eq!(hits1.len(), 3);
        assert!(
            hits1.iter().all(|h| h.memory["scope"] == "global"),
            "scope_filter pushdown must return full top-k strictly from global scope"
        );

        // Second & third searches on unchanged memories MUST hit `HybridReadCache` directly.
        let hits2 = search_memories_hybrid_for_project(
            owner,
            Some("proj-cache-epoch"),
            &memories,
            "WAL checkpoint",
            Some(vec![0.9, 0.1, 0.0, 0.0]),
            Some("global"),
            None,
            3,
            now_ms,
        );
        let hits3 = search_memories_hybrid_for_project(
            owner,
            Some("proj-cache-epoch"),
            &memories,
            "WAL checkpoint",
            Some(vec![0.9, 0.1, 0.0, 0.0]),
            Some("project"),
            None,
            3,
            now_ms,
        );
        assert_eq!(hits2.len(), 3);
        assert_eq!(hits3.len(), 3);
        assert!(hits3.iter().all(|h| h.memory["scope"] == "project"));

        let cache_key = HybridMemoryCacheKey {
            owner_user_id: owner,
            project_uid: Some("proj-cache-epoch".to_owned()),
            expected_dim: Some(4),
        };
        let entry_arc = {
            let cache = hybrid_memory_index_cache().lock().unwrap();
            Arc::clone(cache.get(&cache_key).expect("cache entry present"))
        };
        {
            let guard = entry_arc.read().unwrap();
            assert_eq!(guard.mutation_epoch, 1);
            assert_eq!(guard.read_cache.misses(), 1);
            assert_eq!(guard.read_cache.hits(), 2);
            assert_eq!(guard.read_cache.len(), 1);
        }

        // Mutating a memory advances `mutation_epoch`, clears stale cache entries, and serves fresh hits.
        memories.push((
            1u64,
            json!({
                "id": "m-brand-new",
                "name": "QuantumSupernova unique token",
                "body": "Brand new global memory entry",
                "scope": "global",
                "embedding": [1.0, 0.0, 0.0, 0.0],
                "updated_at_ms": now_ms + 5_000,
            }),
        ));
        let fresh = search_memories_hybrid_for_project(
            owner,
            Some("proj-cache-epoch"),
            &memories,
            "QuantumSupernova",
            Some(vec![1.0, 0.0, 0.0, 0.0]),
            Some("global"),
            None,
            3,
            now_ms + 5_000,
        );
        assert_eq!(fresh[0].memory["id"], "m-brand-new");
        {
            let guard = entry_arc.read().unwrap();
            assert_eq!(guard.mutation_epoch, 2);
            assert_eq!(guard.read_cache.misses(), 2);
            assert_eq!(guard.read_cache.len(), 1);
        }
    }

    #[test]
    fn skill_hybrid_auto_activation_preserves_layer1_sha256_and_invalidates_on_filestamp() {
        let root = temp_dir("skill-auto-act");
        let ws = root.join("ws");
        let skill_dir = ws.join(".tofu").join("skills").join("rust-unsafe-audit");
        fs::create_dir_all(&skill_dir).unwrap();
        let skill_path = skill_dir.join("SKILL.md");
        fs::write(
            &skill_path,
            "---\n\
             name: Rust Unsafe Audit\n\
             description: Audit memory safety and miri checks for FFI crates\n\
             triggers:\n\
               - miri audit\n\
               - ffi safety\n\
             paths:\n\
               - packages/ffi/**/*.rs\n\
             ---\n\
             ## Step 1: Inventory\n\
             List every unsafe block.\n\n\
             ## Step 2: Soundness\n\
             Verify pointer provenance.\n\n\
             ## Step 3: Verification\n\
             Run cargo miri test.\n\n\
             ## Step 4: Extended Reference\n\
             Long appendix reference table omitted inline.\n",
        )
        .unwrap();

        // Layer-1 SHA-256 before and after skill auto-activation in Layer 4.
        let l1_before = build_stable_turn1_context(None, Some(&ws), 7).unwrap();
        let l1_sha_before = sha256_hex(l1_before.as_bytes());
        assert!(l1_before.contains("$rust-unsafe-audit"));
        assert!(!l1_before.contains("List every unsafe block."));

        // 1. Trigger keyword auto-activation (NO `$rust-unsafe-audit` needed!).
        let tail_trigger = build_turn_tail_injection(
            None,
            None,
            Some(&ws),
            7,
            "Please run a miri audit on the allocator",
            true,
        )
        .unwrap();
        assert!(tail_trigger.contains("<skill_instructions id=\"rust-unsafe-audit\""));
        assert!(tail_trigger.contains("activation=\"auto_trigger\""));
        assert!(tail_trigger.contains("List every unsafe block."));
        assert!(tail_trigger.contains("Run cargo miri test."));
        // Structural section overflow pointer instead of mid-sentence clipping!
        assert!(
            !tail_trigger.contains("Long appendix reference table"),
            "4th section must overflow structurally, not be clipped mid-sentence"
        );
        assert!(tail_trigger.contains("Step 4: Extended Reference"));
        assert!(tail_trigger.contains("read_file(\".tofu/skills/rust-unsafe-audit/SKILL.md\")"));

        // 2. File-path glob auto-activation (NO `$rust-unsafe-audit` needed!).
        let tail_path = build_turn_tail_injection(
            None,
            None,
            Some(&ws),
            7,
            "Check packages/ffi/src/bridge.rs for leaks",
            true,
        )
        .unwrap();
        assert!(tail_path.contains("activation=\"auto_path\""));
        assert!(tail_path.contains("Verify pointer provenance."));

        // 3. HybridIndex BM25 metadata auto-activation (NO `$skill-id`, NO trigger, NO path!).
        let tail_hybrid = build_turn_tail_injection(
            None,
            None,
            Some(&ws),
            7,
            "Check memory safety and miri checks for our crates",
            true,
        )
        .unwrap();
        assert!(tail_hybrid.contains("<skill_instructions id=\"rust-unsafe-audit\""));

        // 4. Unrelated greeting must NOT falsely activate the skill.
        let tail_greeting = build_turn_tail_injection(None, None, Some(&ws), 7, "hello!", true);
        assert!(
            tail_greeting
                .as_deref()
                .is_none_or(|s| !s.contains("rust-unsafe-audit")),
            "unrelated greeting must not auto-activate skills: {tail_greeting:?}"
        );

        // Layer-1 SHA-256 remains 100% byte-identical!
        let l1_after = build_stable_turn1_context(None, Some(&ws), 7).unwrap();
        assert_eq!(l1_sha_before, sha256_hex(l1_after.as_bytes()));

        // 5. Updating SKILL.md invalidates the FileStamp HybridIndex cache immediately.
        fs::write(
            &skill_path,
            "---\n\
             name: Rust Unsafe Audit\n\
             description: Updated audit guide\n\
             triggers: [sanitizer-pass]\n\
             ---\n\
             Fresh sanitizer step body.\n",
        )
        .unwrap();
        let tail_refreshed =
            build_turn_tail_injection(None, None, Some(&ws), 7, "Execute sanitizer-pass now", true)
                .unwrap();
        assert!(tail_refreshed.contains("Fresh sanitizer step body."));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_cards_and_rules_use_structural_boundaries_without_mid_sentence_clipping() {
        use tofu_memory::project_memory::{
            ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore,
        };

        let root = temp_dir("structural-cards");
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = ProjectMemoryStore::new(&ws);

        // Create a multi-section lesson card; verify Layer 4 emits the complete
        // summary + explicit read_file pointer rather than mid-sentence `…` clipping.
        let card = store
            .create_item(CreateMemoryRequest {
                id: Some("les-multi-section".into()),
                kind: MemoryKind::Lesson,
                title: "Cargo workspace lockfile hygiene".into(),
                summary: Some(
                    "Always pass --locked --offline so workspace builds remain reproducible."
                        .into(),
                ),
                body: "## Symptom\nLockfile drifted during CI.\n\n## Resolution\nPass --locked --offline on every cargo invocation."
                    .into(),
                tags: vec!["cargo".into(), "lockfile".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();
        let tail = build_turn_tail_injection(
            None,
            None,
            Some(&ws),
            1,
            "How do we maintain cargo workspace lockfile hygiene?",
            true,
        )
        .unwrap();
        assert!(tail.contains(&card.id));
        assert!(tail
            .contains("Always pass --locked --offline so workspace builds remain reproducible."));
        assert!(tail.contains("read_file(\".tofu/memory/lessons/les-multi-section.md\")"));
        assert!(
            !tail.contains('…'),
            "structural card boundaries must not mid-sentence clip with ellipsis: {tail}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_owner_memories_via_authority_clamps_long_utf8_query_on_char_boundary() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::mpsc;
        use tofu_contracts::storage_protocol::{
            read_frame, write_frame, Message, Response, HYBRID_INDEX_MAX_QUERY_CHARS,
        };
        use tofu_storage_client::ClientConfig;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<(String, Value)>();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            loop {
                let Ok(frame) = read_frame(&mut stream) else {
                    break;
                };
                match frame {
                    Message::Hello(hello) => {
                        let schema_id = *hello.schema_ids.last().unwrap();
                        let ack = Message::Response(Response {
                            correlation_id: hello.correlation_id,
                            schema_id,
                            payload: Vec::new(),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        });
                        write_frame(&mut stream, &ack).unwrap();
                        stream.flush().unwrap();
                    }
                    Message::Request(req) => {
                        let payload: Value = serde_json::from_slice(&req.payload).unwrap();
                        let _ = tx.send((req.operation, payload));
                        let reply = Message::Response(Response {
                            correlation_id: req.correlation_id,
                            schema_id: req.schema_id,
                            payload: serde_json::to_vec(&json!({
                                "mode": "bm25",
                                "count": 0,
                                "hits": [],
                            }))
                            .unwrap(),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        });
                        write_frame(&mut stream, &reply).unwrap();
                        stream.flush().unwrap();
                        break;
                    }
                    other => panic!("unexpected storage.v2 frame: {other:?}"),
                }
            }
        });

        let secret = b"hybrid-index-query-clamp-test-secret-0123";
        let client =
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, 7, Some(1))).unwrap();
        let raw_cjk = format!("  \n{}🦀{}\t ", "中".repeat(5_000), "文".repeat(5_000));
        let hits = search_owner_memories_via_authority(
            &client,
            None,
            None,
            7,
            &raw_cjk,
            None,
            None,
            None,
            5,
            1_760_000_000_000,
        )
        .unwrap();
        assert!(hits.is_empty());

        let (op, payload) = rx.recv().unwrap();
        server.join().unwrap();
        assert_eq!(op, "hybrid_index.search");
        let sent_query = payload["query"].as_str().unwrap();
        assert_eq!(sent_query.chars().count(), HYBRID_INDEX_MAX_QUERY_CHARS);
        assert_eq!(sent_query, "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));
    }

    #[test]
    fn flat_memory_import_command_id_is_content_addressed_and_bounded() {
        assert_eq!(
            MAX_RECEIPT_COMMAND_ID_BYTES,
            tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
        );
        let p1 = json!({
            "namespace": MEMORY_NAMESPACE,
            "key": "mem-1",
            "value": {"id": "mem-1", "body": "v1", "nested": {"b": 2, "a": [{"d": 4, "c": 3}]}},
            "expected_version": 0,
        });
        let p2 = json!({
            "expected_version": 0,
            "value": {"nested": {"a": [{"c": 3, "d": 4}], "b": 2}, "body": "v1", "id": "mem-1"},
            "key": "mem-1",
            "namespace": MEMORY_NAMESPACE,
        });

        let (ret1, id1) = flat_memory_import_command_id(7, "mem-1", p1.clone());
        let (_, id2) = flat_memory_import_command_id(7, "mem-1", p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix("mem-import-flat:7:mem-1:")
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        let mut p_changed = p1.clone();
        p_changed["value"]["body"] = json!("v2-edited-on-disk");
        let (_, id_changed) = flat_memory_import_command_id(7, "mem-1", p_changed);
        assert_ne!(id1, id_changed, "changed flat .md content must differ");

        let mut p_ver = p1.clone();
        p_ver["expected_version"] = json!(1);
        let (_, id_ver) = flat_memory_import_command_id(7, "mem-1", p_ver);
        assert_ne!(id1, id_ver, "expected_version must affect cmd_id");

        let mut p_ns = p1.clone();
        p_ns["namespace"] = json!("other_ns");
        let (_, id_ns) = flat_memory_import_command_id(7, "mem-1", p_ns);
        assert_ne!(id1, id_ns, "namespace must affect cmd_id");

        let mut p_tenant = p1.clone();
        p_tenant["tenant_id"] = json!(5);
        let (_, id_tenant) = flat_memory_import_command_id(7, "mem-1", p_tenant);
        assert_ne!(id1, id_tenant, "tenant_id must affect cmd_id");

        let (_, id_owner) = flat_memory_import_command_id(8, "mem-1", p1.clone());
        assert_ne!(id1, id_owner, "owner_user_id must affect cmd_id");

        let long_id = "记".repeat(100);
        let (_, long_cmd1) = flat_memory_import_command_id(7, &long_id, p1.clone());
        let (_, long_cmd2) = flat_memory_import_command_id(7, &long_id, p1.clone());
        let mut p_long_diff = p1.clone();
        p_long_diff["value"]["body"] = json!("v2");
        let (_, long_cmd_diff) = flat_memory_import_command_id(7, &long_id, p_long_diff);
        assert_eq!(long_cmd1, long_cmd2);
        assert_ne!(long_cmd1, long_cmd_diff);
        assert!(long_cmd1.len() <= 200);
        assert!(long_cmd1.chars().count() <= 200);
        assert!(!long_cmd1.as_bytes().contains(&0));

        let (_, nul_cmd) = flat_memory_import_command_id(7, "mem\0bad", p1.clone());
        assert!(nul_cmd.len() <= 200);
        assert!(!nul_cmd.as_bytes().contains(&0));

        for ctrl in ["mem\r1", "mem\n1", "mem\x001", "mem\x7f1"] {
            let (_, cmd) = flat_memory_import_command_id(7, ctrl, p1.clone());
            assert!(cmd.len() <= 200, "{ctrl:?}: {cmd}");
            assert!(
                !cmd.bytes().any(|b| b.is_ascii_control()),
                "{ctrl:?}: {cmd:?}"
            );
            assert!(
                cmd.starts_with("mem-import-flat:7:")
                    && cmd.len() == "mem-import-flat:7:".len() + 64,
                "{ctrl:?}: expected hashed fallback, got {cmd:?}"
            );
            assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
        }
    }

    #[test]
    fn turn_tail_injection_hydrates_stale_code_anchor_lazily_on_matched_hits() {
        use tofu_memory::project_memory::{
            ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore,
        };
        let ws = temp_dir("lazy-stale-hits");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/matched.rs"), "pub fn alpha() {}\n").unwrap();
        fs::write(ws.join("src/unmatched.rs"), "pub fn beta() {}\n").unwrap();

        let store = ProjectMemoryStore::new(&ws);
        store.ensure_initialized().unwrap();
        let matched_anchor = store
            .build_repo_file_anchor("src/matched.rs", Some("matched".into()))
            .unwrap();
        let unmatched_anchor = store
            .build_repo_file_anchor("src/unmatched.rs", Some("unmatched".into()))
            .unwrap();
        store
            .create_item(CreateMemoryRequest {
                id: Some("les-quantum-flux-matched".into()),
                kind: MemoryKind::Lesson,
                title: "Quantum flux calibrator rule".into(),
                summary: Some("Keep quantum flux calibrator aligned in src/matched.rs".into()),
                body: "Quantum flux calibrator invariants live in src/matched.rs.".into(),
                tags: vec!["quantum".into()],
                related_paths: vec!["src/matched.rs".into()],
                evidence: vec![matched_anchor],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Coordinator,
            })
            .unwrap();
        store
            .create_item(CreateMemoryRequest {
                id: Some("les-unrelated-card".into()),
                kind: MemoryKind::Lesson,
                title: "Unrelated botanical gardening tip".into(),
                summary: Some("Water ferns twice weekly".into()),
                body: "Ferns thrive in shade.".into(),
                tags: vec!["plants".into()],
                related_paths: vec!["src/unmatched.rs".into()],
                evidence: vec![unmatched_anchor],
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Coordinator,
            })
            .unwrap();

        // Fast loader must never eagerly mark stale anchors before ranking.
        let fast = load_project_memory_records_fast(&ws, 7);
        assert_eq!(fast.len(), 2);
        assert!(fast
            .iter()
            .all(|(_, v)| v["stale_anchors"].as_array().is_some_and(Vec::is_empty)));

        // Mutate the anchored file AFTER creation: tail injection must still
        // detect and render `(stale-code-anchor)` on the matched hit!
        fs::write(ws.join("src/matched.rs"), "pub fn alpha_v2() {}\n").unwrap();
        let tail = build_turn_tail_injection_with_memories(
            None,
            None,
            Some(&ws),
            7,
            "Explain the quantum flux calibrator",
            true,
            None,
        )
        .expect("tail injection should include matched memory");
        assert!(
            tail.contains("les-quantum-flux-matched"),
            "expected matched card in tail: {tail}"
        );
        assert!(
            tail.contains("stale-code-anchor"),
            "matched card with modified anchor must carry stale-code-anchor badge: {tail}"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn turn1_project_memory_snapshot_gates_by_confirmed_authority_and_filters_l1_stub_rules() {
        use tofu_memory::project_memory::{
            ActorClass, CreateMemoryRequest, MemoryKind, ProjectMemoryStore, ReviewState,
        };

        let root = temp_dir("turn1-authority-gate");
        let ws = root.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = ProjectMemoryStore::new(&ws);

        // 1. Confirmed durable decision (owner) -> MUST appear in Turn-1 snapshot.
        store
            .create_item(CreateMemoryRequest {
                id: Some("dec-confirmed-durable".into()),
                kind: MemoryKind::Decision,
                title: "Use unified root Cargo workspace".into(),
                summary: Some("All 42 Rust crates share one root Cargo.lock.".into()),
                body: "Single lockfile prevents drift.".into(),
                tags: vec!["cargo".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: Some(ReviewState::Confirmed),
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();

        // 2. Pending auto-distilled lesson (compaction) -> MUST be excluded from Turn-1 snapshot.
        store
            .create_item(CreateMemoryRequest {
                id: Some("les-pending-noise".into()),
                kind: MemoryKind::Lesson,
                title: "Fix cd failure in scratch".into(),
                summary: Some("Transient pending auto-distilled noise card.".into()),
                body: "Should not bloat Layer 1.".into(),
                tags: vec!["distilled".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: Some(ReviewState::Pending),
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Compaction,
            })
            .unwrap();

        // 3. Confirmed era digest -> MUST be excluded from Turn-1 snapshot (lazy on-demand).
        store
            .create_item(CreateMemoryRequest {
                id: Some("dig-era-1".into()),
                kind: MemoryKind::Digest,
                title: "Era #1 Digest".into(),
                summary: Some("Historical episode rollup digest.".into()),
                body: "Era rollup body.".into(),
                tags: vec!["era".into()],
                related_paths: vec![],
                evidence: vec![],
                trust: None,
                review_state: Some(ReviewState::Confirmed),
                visibility: None,
                supersedes_id: None,
                source_fingerprint: None,
                author_agent: None,
                actor: ActorClass::Owner,
            })
            .unwrap();

        // 4. Clean rule + corrupted L1 ArgStub rule -> only clean rule appears in Turn-1 snapshot.
        store
            .mutate_rule(
                "clean.rule",
                Some("Always verify before landing."),
                ActorClass::Owner,
                None,
            )
            .unwrap();
        store
            .mutate_rule(
                "corrupted.rule",
                Some("Prefix ...[L1 ArgStub: omitted 700 bytes | call recall_span(seq_start=1381, seq_end=1381)]... suffix"),
                ActorClass::Compaction,
                None,
            )
            .unwrap();

        let snap = build_project_memory_turn1_snapshot(&ws).expect("turn1 snapshot expected");
        assert!(snap.contains("Use unified root Cargo workspace"));
        assert!(snap.contains("clean.rule"));
        assert!(
            !snap.contains("Fix cd failure in scratch"),
            "pending-review card must not bloat Turn-1 snapshot: {snap}"
        );
        assert!(
            !snap.contains("Era #1 Digest"),
            "era digest must not bloat Turn-1 snapshot: {snap}"
        );
        assert!(
            !snap.contains("corrupted.rule") && !snap.contains("L1 ArgStub"),
            "corrupted L1 stub rule must be filtered from Turn-1 snapshot: {snap}"
        );
        assert!(
            snap.contains("1 pending-review candidate(s), 1 era digest(s)"),
            "omission summary pointer must be present: {snap}"
        );

        let _ = fs::remove_dir_all(&ws);
    }
}
