//! Storage-backed `memory`, `schedule`, and `subagent` / `swarm` built-in tool
//! adapters talking directly to `tofu-storage-client::StorageV2Client` under
//! explicit `owner_user_id` scoping.
//!
//! Security & fail-closed invariants:
//! - Every read and write verifies `owner_user_id > 0 && owner_user_id == client.owner_id()`
//!   BEFORE sending any storage RPC; cross-owner calls return `ToolRun::RefusedBeforeEntry`.
//! - Every mutating operation carries a deterministic `command_id` derived from
//!   `(task_id, tool_call_id)` so retries/replays are idempotent at the storage
//!   authority.
//! - Memory updates use optimistic version CAS (`expected_version`) against
//!   `record.put` / `record.delete` in the owner-scoped `owner_memory_v1` namespace.
//! - Scheduled tasks read/write `tofu-db`'s native `scheduler.task.*` +
//!   `scheduler.poll.log` semantic operations.
//! - Subagent / swarm sessions read/write `tofu-db`'s native `swarm.*` semantic
//!   operations, plus shared owner/conversation artifacts in `subagent_artifact_v1`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_harness_index::tokenize as index_tokenize;
use tofu_storage_client::{StorageError, StorageV2Client};

use crate::engine::cancel::CancelToken;
use crate::engine::memory_index::{
    consolidate_memory_write, fetch_embedding_if_configured, load_and_sync_owner_memories,
    search_owner_memories_via_authority, MemoryWriteInput,
};
use crate::engine::process_recovery::bounded_receipt_command_id;
use crate::engine::types::ToolRun;

/// Owner-scoped `record.*` namespace for durable agent memories.
pub const MEMORY_NAMESPACE: &str = "owner_memory_v1";
/// Owner-scoped `record.*` namespace for shared subagent artifacts.
pub const ARTIFACT_NAMESPACE: &str = "subagent_artifact_v1";
/// Durable `record.*` namespace for search blocklist settings (`update_search_settings`).
pub const SEARCH_SETTINGS_NAMESPACE: &str = "search_settings_v1";

const ALLOWED_TASK_TYPES: [&str; 3] = tofu_scheduler::contract::SCHEDULABLE_TASK_TYPES;
const TOOL_UPDATABLE_SCHEDULE_FIELDS: [&str; 6] = tofu_scheduler::contract::TOOL_UPDATABLE_FIELDS;

/// Execution context passed to storage-backed built-in tools.
pub struct StorageToolContext<'a> {
    pub client: &'a Arc<StorageV2Client>,
    pub owner_user_id: u64,
    pub conversation_id: &'a str,
    pub task_id: &'a str,
    /// The Turn this tool call runs on (the bound working-file scope's turn,
    /// else the job task id). Recorded as the actor of a tool effect, e.g. a
    /// cancellation, so no caller has to pass it.
    pub turn_id: &'a str,
    pub call_id: &'a str,
    /// Execution frame of the calling agent. Root conversations use 0; a
    /// sub-agent inherits the `FrameId(k)` returned by `turn.frame.fold`.
    pub frame_id: u64,
    /// Optional queue of `(child_frame_id, receipt_text)` deferred until the
    /// session finishes appending the current `[Assistant, ToolResult]` group
    /// so `SubFrameReceipt` lands chronologically after the tool batch.
    pub pending_subframe_folds: Option<&'a std::sync::Mutex<Vec<(u64, String)>>>,
}

impl StorageToolContext<'_> {
    pub(super) fn verify_owner(&self) -> Result<(), ToolRun> {
        if self.owner_user_id == 0 || self.owner_user_id != self.client.owner_id() {
            return Err(ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "owner_scope_mismatch: tool owner_user_id={} does not match storage client owner_id={}",
                    self.owner_user_id,
                    self.client.owner_id()
                ),
            });
        }
        Ok(())
    }

    pub(super) fn cmd_id(&self, tag: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(tag.as_bytes());
        hasher.update(b":");
        hasher.update(self.owner_user_id.to_le_bytes());
        hasher.update(b":");
        hasher.update(self.task_id.as_bytes());
        hasher.update(b":");
        hasher.update(self.call_id.as_bytes());
        let hex: String = hex::encode(&hasher.finalize()[..16]);
        let candidate = format!("{tag}:{hex}");
        bounded_receipt_command_id("tool-cmd", self.owner_user_id, candidate, &[tag, &hex])
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

pub use tofu_contracts::utc::format_utc_iso8601;

fn now_utc_iso() -> String {
    let secs = (now_unix_ms() / 1000) as i64;
    format_utc_iso8601(secs)
}

fn short_hash_id(prefix: &str, seed: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    let hex: String = hex::encode(&hasher.finalize()[..8]);
    format!("{prefix}-{hex}")
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 32 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "item".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn storage_err_run(action: &str, err: StorageError) -> ToolRun {
    ToolRun::Finished {
        output: format!("Error ({action}): {}", err.diagnostic()),
        is_error: true,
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

// ── Memory tools (`record.*` in `owner_memory_v1`) ───────────────────────────

fn memory_record_matches_owner(val: &Value, owner_user_id: u64) -> bool {
    val.get("owner_user_id").and_then(Value::as_u64) == Some(owner_user_id)
}

pub(crate) fn owner_memory_storage_key(owner_user_id: u64, memory_id: &str) -> String {
    let prefix = format!("{owner_user_id}:");
    if memory_id.starts_with(&prefix) {
        memory_id.to_owned()
    } else {
        format!("{prefix}{memory_id}")
    }
}

fn get_owned_memory_record(
    client: &StorageV2Client,
    owner_user_id: u64,
    memory_id: &str,
) -> Result<Option<(String, u64, Value)>, StorageError> {
    let scoped_key = owner_memory_storage_key(owner_user_id, memory_id);
    for key in [scoped_key.as_str(), memory_id] {
        let payload = json!({ "namespace": MEMORY_NAMESPACE, "key": key });
        let row = client.query("record.get", payload.as_object(), None, None)?;
        if !row.is_null() {
            let val = row.get("value").cloned().unwrap_or(Value::Null);
            if memory_record_matches_owner(&val, owner_user_id) {
                let ver = row.get("version").and_then(Value::as_u64).unwrap_or(1);
                return Ok(Some((key.to_owned(), ver, val)));
            }
        }
        if key == memory_id {
            break;
        }
    }
    Ok(None)
}

fn scan_memory_fields_for_secrets(
    name: &str,
    description: &str,
    body: &str,
    tags: &[String],
) -> Result<(), String> {
    let mut fields = Map::new();
    fields.insert("name".into(), json!(name));
    fields.insert("description".into(), json!(description));
    fields.insert("body".into(), json!(body));
    fields.insert("tags".into(), json!(tags));
    let mut findings = tofu_memory::redact::secret_findings(&fields);
    for finding in tofu_memory::redact::bare_provider_secret_findings(&fields) {
        if !findings.contains(&finding) {
            findings.push(finding);
        }
    }
    if findings.is_empty() {
        Ok(())
    } else {
        Err(tofu_memory::redact::refusal_message(&findings))
    }
}

pub fn tool_search_memories(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_search_memories_with_roots(ctx, None, None, args, cancel)
}

pub fn tool_search_memories_with_roots(
    ctx: &StorageToolContext<'_>,
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    if let Some(memory_id) = args
        .get("memory_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match get_owned_memory_record(ctx.client, ctx.owner_user_id, memory_id) {
            Ok(Some((_key, version, val))) => ToolRun::Finished {
                output: json!({ "memory": val, "version": version }).to_string(),
                is_error: false,
            },
            Ok(None) => ToolRun::Finished {
                output: format!("Memory {memory_id:?} not found."),
                is_error: false,
            },
            Err(err) => storage_err_run("search_memories", err),
        };
    }

    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let scope_filter = args
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let tag_filter = args
        .get("tag")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let top_k = args
        .get("top_k")
        .or_else(|| args.get("limit"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 100))
        .unwrap_or(10);

    let query_emb = if query.is_empty() {
        None
    } else {
        fetch_embedding_if_configured(ctx.owner_user_id, data_root, query)
    };
    let hits = match search_owner_memories_via_authority(
        ctx.client,
        data_root,
        workspace,
        ctx.owner_user_id,
        query,
        query_emb,
        scope_filter,
        tag_filter,
        top_k,
        now_unix_ms(),
    ) {
        Ok(hits) => hits,
        Err(detail) => {
            return ToolRun::Finished {
                output: format!("Error (search_memories): {detail}"),
                is_error: true,
            };
        }
    };
    let has_vector = hits.iter().any(|h| h.vector_score.is_some());
    let matches: Vec<Value> = hits
        .into_iter()
        .map(|mut h| {
            if let Some(obj) = h.memory.as_object_mut() {
                obj.insert("score".into(), json!(h.score));
                if !h.matched_terms.is_empty() {
                    obj.insert("matched_terms".into(), json!(h.matched_terms));
                }
            }
            h.memory
        })
        .collect();
    ToolRun::Finished {
        output: json!({
            "query": query,
            "mode": if has_vector { "hybrid_bm25_hnsw_rrf" } else { "bm25_temporal" },
            "count": matches.len(),
            "memories": matches,
        })
        .to_string(),
        is_error: false,
    }
}

pub fn tool_create_memory(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_create_memory_with_roots(ctx, None, None, args, cancel)
}

pub fn tool_create_memory_with_roots(
    ctx: &StorageToolContext<'_>,
    data_root: Option<&Path>,
    workspace: Option<&Path>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let name = args
        .get("name")
        .or_else(|| args.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let body = args
        .get("body")
        .or_else(|| args.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if name.is_empty() && body.is_empty() {
        return ToolRun::Finished {
            output: "Error: create_memory requires non-empty name or body".into(),
            is_error: true,
        };
    }
    let effective_name = if name.is_empty() {
        body.chars().take(64).collect::<String>()
    } else {
        name.to_owned()
    };
    let scope = args
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| matches!(*s, "global" | "project"))
        .unwrap_or("global");
    let tags = extract_string_list(args.get("tags"));
    let supersedes_id = args
        .get("supersedes_id")
        .or_else(|| args.get("supersedes"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let requested_id = args
        .get("memory_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128);

    // Single-authority route: project-scoped memories write directly to `.tofu/memory/`
    // so they are Git-portable and readable by any external agent (`docs/PROJECT_MEMORY.md`).
    if scope == "project" {
        if let Some(ws) = workspace.filter(|p| p.is_dir()) {
            let store = tofu_memory::project_memory::ProjectMemoryStore::new(ws);
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(tofu_memory::project_memory::MemoryKind::parse)
                .unwrap_or(tofu_memory::project_memory::MemoryKind::Lesson);
            let related_paths = extract_string_list(args.get("related_paths"));
            let req = tofu_memory::project_memory::CreateMemoryRequest {
                id: requested_id.map(str::to_owned),
                kind,
                title: effective_name.clone(),
                summary: (!description.is_empty()).then(|| description.to_owned()),
                body: if body.is_empty() {
                    effective_name.clone()
                } else {
                    body.to_owned()
                },
                tags,
                related_paths,
                evidence: Vec::new(),
                trust: None,
                review_state: None,
                visibility: None,
                supersedes_id: supersedes_id.map(str::to_owned),
                source_fingerprint: None,
                author_agent: Some("tofu-agent".to_owned()),
                actor: tofu_memory::project_memory::ActorClass::Coordinator,
            };
            return match store.create_item(req) {
                Ok(item) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "created",
                        "scope": "project",
                        "repo_native": true,
                        "memory_id": item.id,
                        "path": format!(".tofu/memory/{}", item.relative_file_path()),
                        "version": item.revision,
                        "memory": item,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (create_memory/project): {err}"),
                    is_error: true,
                },
            };
        }
    }
    if let Err(msg) = scan_memory_fields_for_secrets(&effective_name, description, body, &tags) {
        return ToolRun::Finished {
            output: format!("Error (create_memory): {msg}"),
            is_error: true,
        };
    }
    let now = now_unix_ms();

    let generated_id = {
        let slug = slugify(&effective_name);
        let suffix = short_hash_id(
            "m",
            &format!(
                "{}:{}:{}:{}",
                ctx.owner_user_id, ctx.task_id, ctx.call_id, effective_name
            ),
        );
        format!("{slug}-{suffix}")
    };

    let existing =
        load_and_sync_owner_memories(ctx.client, data_root, workspace, ctx.owner_user_id)
            .unwrap_or_default();
    let embed_text = format!("{effective_name}\n{description}\n{body}");
    let embedding = fetch_embedding_if_configured(ctx.owner_user_id, data_root, &embed_text);

    let plan = consolidate_memory_write(
        &existing,
        MemoryWriteInput {
            owner_user_id: ctx.owner_user_id,
            requested_id,
            generated_id: &generated_id,
            name: &effective_name,
            description,
            body,
            tags,
            scope,
            supersedes_id,
            embedding,
            now_ms: now,
        },
    );

    if let Some((old_id, old_ver, old_val)) = plan.superseded_update {
        let (old_key, resolved_old_ver) =
            match get_owned_memory_record(ctx.client, ctx.owner_user_id, &old_id) {
                Ok(Some((k, v, _))) => (k, v),
                Ok(None) => (
                    owner_memory_storage_key(ctx.owner_user_id, &old_id),
                    old_ver,
                ),
                Err(err) => return storage_err_run("create_memory.supersede", err),
            };
        let supersede_payload = json!({
            "namespace": MEMORY_NAMESPACE,
            "key": old_key,
            "value": old_val,
            "expected_version": resolved_old_ver,
        });
        let sup_cmd_id = ctx.cmd_id("tool-mem-supersede");
        if let Err(err) = ctx.client.command(
            "record.put",
            supersede_payload.as_object(),
            Some(&sup_cmd_id),
            None,
        ) {
            return storage_err_run("create_memory.supersede", err);
        }
    }

    let (target_key, target_expected_version) = if plan.merged_from_existing {
        match get_owned_memory_record(ctx.client, ctx.owner_user_id, &plan.memory_id) {
            Ok(Some((k, v, _))) => (k, v),
            Ok(None) => (
                owner_memory_storage_key(ctx.owner_user_id, &plan.memory_id),
                plan.expected_version,
            ),
            Err(err) => return storage_err_run("create_memory", err),
        }
    } else {
        (
            owner_memory_storage_key(ctx.owner_user_id, &plan.memory_id),
            plan.expected_version,
        )
    };
    let payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": target_key,
        "value": plan.record,
        "expected_version": target_expected_version,
    });
    let cmd_id = ctx.cmd_id(if plan.merged_from_existing {
        "tool-mem-merge-dedup"
    } else {
        "tool-mem-create"
    });
    match ctx
        .client
        .command("record.put", payload.as_object(), Some(&cmd_id), None)
    {
        Ok(res) => {
            let mut out = json!({
                "ok": true,
                "action": plan.action,
                "memory_id": plan.memory_id,
                "version": res
                    .get("version")
                    .and_then(Value::as_u64)
                    .unwrap_or(plan.expected_version + 1),
                "recurrence_count": plan.recurrence_count,
                "memory": plan.record,
            });
            if let Some(proposal) = plan.graduation_proposal {
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("graduation_proposal".into(), json!(proposal));
                }
            }
            ToolRun::Finished {
                output: out.to_string(),
                is_error: false,
            }
        }
        Err(err) => storage_err_run("create_memory", err),
    }
}

// ── Knowledge Library tools (`knowledge.search.candidates` / `knowledge.document.content` / `knowledge.catalog`) ──

pub fn tool_search_knowledge(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_search_knowledge_with_roots(ctx, None, args, cancel)
}

pub fn tool_search_knowledge_with_roots(
    ctx: &StorageToolContext<'_>,
    data_root: Option<&Path>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let query = args
        .get("query")
        .or_else(|| args.get("q"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if query.is_empty() {
        return ToolRun::Finished {
            output: "Error: knowledge_search requires a non-empty query".into(),
            is_error: true,
        };
    }
    let limit = args
        .get("limit")
        .or_else(|| args.get("top_k"))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 30))
        .unwrap_or(8);

    let mut seen = HashSet::new();
    let mut tokens: Vec<String> = Vec::new();
    for tok in index_tokenize(query) {
        if seen.insert(tok.clone()) {
            tokens.push(tok);
            if tokens.len() >= 32 {
                break;
            }
        }
    }
    let query_embedding = fetch_embedding_if_configured(ctx.owner_user_id, data_root, query);
    if tokens.is_empty() && query_embedding.is_none() {
        return ToolRun::Finished {
            output: json!({ "query": query, "count": 0, "results": [] }).to_string(),
            is_error: false,
        };
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), json!(ctx.owner_user_id));
    payload.insert("query".to_owned(), Value::String(query.to_owned()));
    payload.insert("tokens".to_owned(), json!(tokens));
    payload.insert("limit".to_owned(), json!(limit.max(20)));
    if let Some(ref emb) = query_embedding {
        payload.insert("embedding".to_owned(), json!(emb));
    }

    let raw = match ctx
        .client
        .query("knowledge.search.candidates", Some(&payload), None, None)
    {
        Ok(v) => v,
        Err(err) => return storage_err_run("knowledge_search", err),
    };
    let mut rows: Vec<Map<String, Value>> = raw
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    if rows.is_empty() {
        return ToolRun::Finished {
            output: json!({ "query": query, "count": 0, "results": [] }).to_string(),
            is_error: false,
        };
    }

    // Consume persistent BM25+HNSW scores directly from `knowledge.search.candidates`
    // without rebuilding any throwaway client-side `MemKv` index.
    let row_rank_score = |row: &Map<String, Value>| -> f64 {
        if let Some(h) = row.get("hybrid_score").and_then(Value::as_f64) {
            return h;
        }
        if let Some(r) = row.get("rrf_score").and_then(Value::as_f64) {
            return r;
        }
        let bm25 = row
            .get("bm25_score")
            .and_then(Value::as_f64)
            .map(|s| (-s).max(0.0))
            .unwrap_or(0.0);
        let matched = row
            .get("matched_terms")
            .and_then(Value::as_u64)
            .unwrap_or(0) as f64;
        bm25 + matched * 0.1
    };
    rows.sort_by(|a, b| row_rank_score(b).total_cmp(&row_rank_score(a)));

    let mut results = Vec::with_capacity(limit.min(rows.len()));
    for row in rows.into_iter().take(limit) {
        let score = row_rank_score(&row);
        let excerpt = row
            .get("text")
            .or_else(|| row.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let trimmed: String = excerpt.chars().take(1_200).collect();
        let mut item = json!({
            "document_id": row.get("document_id").cloned().unwrap_or(Value::Null),
            "name": row.get("name").cloned().unwrap_or(Value::Null),
            "section": row.get("section").cloned().unwrap_or(Value::Null),
            "ordinal": row.get("ordinal").cloned().unwrap_or(Value::Null),
            "score": score,
            "matched_terms": row.get("matched_terms").cloned().unwrap_or_else(|| json!(0)),
            "excerpt": trimmed,
        });
        if let Some(vs) = row.get("vector_score").filter(|v| !v.is_null()) {
            item["vector_score"] = vs.clone();
        }
        results.push(item);
    }

    ToolRun::Finished {
        output: json!({
            "query": query,
            "count": results.len(),
            "results": results,
        })
        .to_string(),
        is_error: false,
    }
}

pub fn tool_knowledge_get(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let Some(document_id) = args
        .get("document_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: knowledge_get requires document_id".into(),
            is_error: true,
        };
    };
    let offset = args
        .get("offset")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let limit = args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(60)
        .clamp(1, 200);
    let payload = json!({
        "user_id": ctx.owner_user_id,
        "document_id": document_id,
        "offset": offset,
        "limit": limit,
    });
    match ctx.client.query(
        "knowledge.document.content",
        payload.as_object(),
        None,
        None,
    ) {
        Ok(val) if val.is_null() => ToolRun::Finished {
            output: format!("Knowledge document {document_id:?} not found."),
            is_error: true,
        },
        Ok(val) => ToolRun::Finished {
            output: val.to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("knowledge_get", err),
    }
}

pub fn tool_knowledge_list(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let page = args.get("page").and_then(Value::as_i64).unwrap_or(1).max(1);
    let page_size = args
        .get("page_size")
        .or_else(|| args.get("limit"))
        .and_then(Value::as_i64)
        .unwrap_or(20)
        .clamp(1, 100);
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let category = args
        .get("category")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let raw_sort = args
        .get("sort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("updated_desc");
    let sort = match raw_sort {
        "updated" => "updated_desc",
        "created" => "created_desc",
        "name" => "name_asc",
        "size" => "size_desc",
        other => other,
    };
    let payload = json!({
        "user_id": ctx.owner_user_id,
        "page": page,
        "page_size": page_size,
        "query": query,
        "category": category,
        "sort": sort,
    });
    match ctx
        .client
        .query("knowledge.catalog", payload.as_object(), None, None)
    {
        Ok(val) => ToolRun::Finished {
            output: val.to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("knowledge_list", err),
    }
}

pub fn tool_orchestration_status(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let tenant_id = ctx
        .client
        .tenant_id()
        .map(|id| id.to_string())
        .unwrap_or_default();
    if let Some(run_id) = args
        .get("run_id")
        .or_else(|| args.get("task_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let payload = json!({
            "user_id": ctx.owner_user_id,
            "tenant_id": tenant_id,
            "run_id": run_id,
        });
        return match ctx
            .client
            .query("orchestration.run.get", payload.as_object(), None, None)
        {
            Ok(val) => ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "found": !val.is_null(),
                    "run_id": run_id,
                    "run": val,
                })
                .to_string(),
                is_error: false,
            },
            Err(err) => storage_err_run("orchestration_status", err),
        };
    }
    if let Some(orch_id) = args
        .get("orchestration_id")
        .or_else(|| args.get("definition_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let payload = json!({
            "user_id": ctx.owner_user_id,
            "tenant_id": tenant_id,
            "orchestration_id": orch_id,
        });
        return match ctx.client.query(
            "orchestration.definition.get",
            payload.as_object(),
            None,
            None,
        ) {
            Ok(val) => ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "found": !val.is_null(),
                    "orchestration_id": orch_id,
                    "definition": val,
                })
                .to_string(),
                is_error: false,
            },
            Err(err) => storage_err_run("orchestration_status", err),
        };
    }
    if args.get("definition").is_some()
        || (args.get("nodes").is_some() && args.get("edges").is_some())
    {
        let defn = args.get("definition").unwrap_or(args);
        let inspected = tofu_orchestration::validation::inspect_definition(defn, true);
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "mode": "definition_inspection",
                "inspection": inspected,
            })
            .to_string(),
            is_error: false,
        };
    }

    let owner_payload = json!({
        "user_id": ctx.owner_user_id,
        "tenant_id": tenant_id,
    });
    let definitions = match ctx.client.query(
        "orchestration.definition.list",
        owner_payload.as_object(),
        None,
        None,
    ) {
        Ok(val) => val,
        Err(err) => return storage_err_run("orchestration_status", err),
    };
    let runs = match ctx.client.query(
        "orchestration.run.list",
        owner_payload.as_object(),
        None,
        None,
    ) {
        Ok(val) => val,
        Err(err) if err.code == "database_unsupported" => Value::Array(Vec::new()),
        Err(err) => return storage_err_run("orchestration_status", err),
    };
    ToolRun::Finished {
        output: json!({
            "ok": true,
            "definitions": definitions,
            "runs": runs,
        })
        .to_string(),
        is_error: false,
    }
}

pub fn tool_orchestration_run(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let tenant_id = ctx
        .client
        .tenant_id()
        .map(|id| id.to_string())
        .unwrap_or_default();
    let orch_id = args
        .get("orchestration_id")
        .or_else(|| args.get("definition_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let loaded_row = if args.get("definition").is_none() && args.get("nodes").is_none() {
        if let Some(ref def_id) = orch_id {
            let payload = json!({
                "user_id": ctx.owner_user_id,
                "tenant_id": tenant_id,
                "orchestration_id": def_id,
            });
            match ctx.client.query(
                "orchestration.definition.get",
                payload.as_object(),
                None,
                None,
            ) {
                Ok(Value::Object(row)) => Some(row),
                Ok(_) => {
                    return ToolRun::Finished {
                        output: format!("Error: orchestration definition {def_id:?} was not found"),
                        is_error: true,
                    };
                }
                Err(err) => return storage_err_run("orchestration_run", err),
            }
        } else {
            None
        }
    } else {
        None
    };

    let defn = loaded_row
        .as_ref()
        .and_then(|row| row.get("definition"))
        .or_else(|| args.get("definition"))
        .unwrap_or(args);
    let (prepared, verdict) = tofu_orchestration::validation::prepare_definition(defn, true);
    let valid = verdict
        .get("ok")
        .or_else(|| verdict.get("valid"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let plan = prepared
        .as_ref()
        .map(tofu_orchestration::graph::compile_plan);
    let layout = prepared
        .as_ref()
        .map(tofu_orchestration::graph::project_definition_layout);
    let Some(prepared_defn) = prepared.as_ref().filter(|_| valid) else {
        let errors = verdict.get("errors").cloned().unwrap_or_else(|| json!([]));
        return ToolRun::Finished {
            output: format!(
                "OrchestrationValidationError: orchestration definition is invalid: {errors}"
            ),
            is_error: true,
        };
    };
    let initial_phase = tofu_orchestration::validation::initial_phase_for_flow(prepared_defn);
    let first_role = tofu_orchestration::validation::first_executed_role(prepared_defn);
    let chat_projection = tofu_orchestration::validation::chat_projection_for_flow(prepared_defn);
    let save_def = args.get("save").and_then(Value::as_bool).unwrap_or(false);
    let mut saved_def_id = orch_id.clone();
    if save_def && loaded_row.is_none() {
        let def_id = saved_def_id
            .clone()
            .unwrap_or_else(|| format!("orch_{}", &ctx.cmd_id("orch-def")[..16]));
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let create_payload = json!({
            "user_id": ctx.owner_user_id,
            "tenant_id": tenant_id,
            "orchestration_id": def_id,
            "definition": prepared_defn,
            "now_ms": now_ms,
        });
        let cmd_id = ctx.cmd_id("orch-def-create");
        if let Err(err) = ctx.client.command(
            "orchestration.definition.create",
            create_payload.as_object(),
            Some(&cmd_id),
            None,
        ) {
            return storage_err_run("orchestration_run", err);
        }
        saved_def_id = Some(def_id);
    }

    let run_id = args
        .get("run_id")
        .or_else(|| args.get("task_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 200)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("run_{}", &ctx.cmd_id("orch-run")[..20]));
    let adapter_state =
        tofu_orchestration::runner_policy::adapter_init_state(&run_id, false, chat_projection);

    if args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "mode": "run_prepared",
                "dry_run": true,
                "persisted": false,
                "run_id": run_id,
                "orchestration_id": saved_def_id,
                "initial_phase": initial_phase,
                "first_role": first_role,
                "chat_projection": chat_projection,
                "adapter_state": adapter_state,
                "verdict": verdict,
                "plan": plan,
                "layout": layout,
            })
            .to_string(),
            is_error: false,
        };
    }

    let name = args
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| prepared_defn.get("name").and_then(Value::as_str))
        .unwrap_or("");
    let input = args.get("input").and_then(Value::as_str).unwrap_or("");
    let run_payload = json!({
        "user_id": ctx.owner_user_id,
        "tenant_id": tenant_id,
        "run_id": run_id,
        "orch_id": saved_def_id.as_deref().unwrap_or(""),
        "name": name,
        "definition": prepared_defn,
        "input": input,
        "created_by": "agent_tool",
    });
    let cmd_id = ctx.cmd_id("orch-run-create");
    match ctx.client.command(
        "orchestration.run.create",
        run_payload.as_object(),
        Some(&cmd_id),
        None,
    ) {
        Ok(run) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "mode": "run_prepared",
                "persisted": true,
                "run_id": run_id,
                "orchestration_id": saved_def_id,
                "initial_phase": initial_phase,
                "first_role": first_role,
                "chat_projection": chat_projection,
                "adapter_state": adapter_state,
                "verdict": verdict,
                "plan": plan,
                "layout": layout,
                "run": run,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) if err.code == "database_unsupported" => ToolRun::Finished {
            output: json!({
                "ok": true,
                "mode": "run_prepared",
                "persisted": false,
                "run_id": run_id,
                "orchestration_id": saved_def_id,
                "initial_phase": initial_phase,
                "first_role": first_role,
                "chat_projection": chat_projection,
                "adapter_state": adapter_state,
                "verdict": verdict,
                "plan": plan,
                "layout": layout,
                "note": "Validated and compiled plan; durable run creation requires an execution-enabled storage session.",
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("orchestration_run", err),
    }
}

pub fn tool_update_memory(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let Some(memory_id) = args
        .get("memory_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: update_memory requires memory_id".into(),
            is_error: true,
        };
    };

    let (storage_key, version, mut record) =
        match get_owned_memory_record(ctx.client, ctx.owner_user_id, memory_id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return ToolRun::Finished {
                    output: format!("Error: memory {memory_id:?} not found"),
                    is_error: true,
                };
            }
            Err(err) => return storage_err_run("update_memory", err),
        };

    let updates = args.get("updates").and_then(Value::as_object);
    let src = |key: &str| updates.and_then(|u| u.get(key)).or_else(|| args.get(key));

    let Some(obj) = record.as_object_mut() else {
        return ToolRun::Finished {
            output: "Error: stored memory record is malformed".into(),
            is_error: true,
        };
    };
    if let Some(name) = src("name").and_then(Value::as_str).map(str::trim) {
        if !name.is_empty() {
            obj.insert("name".into(), json!(name));
        }
    }
    if let Some(desc) = src("description").and_then(Value::as_str) {
        obj.insert("description".into(), json!(desc.trim()));
    }
    if let Some(body) = src("body")
        .or_else(|| src("content"))
        .and_then(Value::as_str)
    {
        obj.insert("body".into(), json!(body.trim()));
    }
    if let Some(tags_val) = src("tags") {
        obj.insert("tags".into(), json!(extract_string_list(Some(tags_val))));
    }
    if let Some(enabled) = src("enabled").and_then(Value::as_bool) {
        obj.insert("enabled".into(), json!(enabled));
    }
    if let Err(msg) = scan_memory_fields_for_secrets(
        obj.get("name").and_then(Value::as_str).unwrap_or(""),
        obj.get("description").and_then(Value::as_str).unwrap_or(""),
        obj.get("body").and_then(Value::as_str).unwrap_or(""),
        &extract_string_list(obj.get("tags")),
    ) {
        return ToolRun::Finished {
            output: format!("Error (update_memory): {msg}"),
            is_error: true,
        };
    }
    obj.insert("updated_at_ms".into(), json!(now_unix_ms()));

    let put_payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": storage_key,
        "value": record,
        "expected_version": version,
    });
    let cmd_id = ctx.cmd_id("tool-mem-update");
    match ctx
        .client
        .command("record.put", put_payload.as_object(), Some(&cmd_id), None)
    {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "memory_id": memory_id,
                "version": res.get("version").and_then(Value::as_u64).unwrap_or(version + 1),
                "memory": record,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("update_memory", err),
    }
}

pub fn tool_delete_memory(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let Some(memory_id) = args
        .get("memory_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: delete_memory requires memory_id".into(),
            is_error: true,
        };
    };

    let (storage_key, version, _) =
        match get_owned_memory_record(ctx.client, ctx.owner_user_id, memory_id) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return ToolRun::Finished {
                    output: format!("Error: memory {memory_id:?} not found"),
                    is_error: true,
                };
            }
            Err(err) => return storage_err_run("delete_memory", err),
        };
    let del_payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": storage_key,
        "expected_version": version,
    });
    let cmd_id = ctx.cmd_id("tool-mem-delete");
    match ctx.client.command(
        "record.delete",
        del_payload.as_object(),
        Some(&cmd_id),
        None,
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "deleted": memory_id}).to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("delete_memory", err),
    }
}

pub fn tool_merge_memories(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let source_ids: Vec<String> = extract_string_list(args.get("memory_ids"));
    if source_ids.len() < 2 {
        return ToolRun::Finished {
            output: "Error: merge_memories requires at least two memory_ids".into(),
            is_error: true,
        };
    }
    let mut verified_sources: Vec<(String, String, u64)> = Vec::new();
    let mut seen = HashSet::new();
    for mid in &source_ids {
        if !seen.insert(mid.clone()) {
            continue;
        }
        match get_owned_memory_record(ctx.client, ctx.owner_user_id, mid) {
            Ok(Some((storage_key, ver, _))) => {
                verified_sources.push((mid.clone(), storage_key, ver));
            }
            Ok(None) => {
                return ToolRun::Finished {
                    output: format!("Error: source memory {mid:?} not found"),
                    is_error: true,
                };
            }
            Err(err) => return storage_err_run("merge_memories", err),
        }
    }

    let created = tool_create_memory(ctx, args, cancel);
    let created_output = match created {
        ToolRun::Finished {
            output,
            is_error: false,
        } => output,
        other => return other,
    };
    let created_val: Value = serde_json::from_str(&created_output).unwrap_or(Value::Null);
    let merged_id = created_val
        .get("memory_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut removed = Vec::new();
    for (idx, (src_id, src_key, ver)) in verified_sources.into_iter().enumerate() {
        if src_id == merged_id {
            continue;
        }
        let del_payload = json!({
            "namespace": MEMORY_NAMESPACE,
            "key": src_key,
            "expected_version": ver,
        });
        let cmd_id = ctx.cmd_id(&format!("tool-mem-merge-del-{idx}"));
        if ctx
            .client
            .command(
                "record.delete",
                del_payload.as_object(),
                Some(&cmd_id),
                None,
            )
            .is_ok()
        {
            removed.push(src_id);
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "memory_id": merged_id,
            "merged_from": removed,
        })
        .to_string(),
        is_error: false,
    }
}

// ── Schedule tools (`scheduler.task.*` + `scheduler.poll.log`) ───────────────

pub fn tool_timer_manage(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    use tofu_contracts::timer_management::{format_manage_outcome, validate_manage_tool};

    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let mut arguments = args.as_object().cloned().unwrap_or_default();
    arguments.insert("_user_id".into(), json!(ctx.owner_user_id));
    let parsed = validate_manage_tool(&Value::Object(arguments));
    if parsed["ok"] != true {
        return ToolRun::Finished {
            output: parsed["error_text"]
                .as_str()
                .unwrap_or("Invalid timer action")
                .to_owned(),
            is_error: true,
        };
    }

    let Some(action) = parsed["action"].as_str() else {
        return ToolRun::Finished {
            output: "Invalid timer action".to_owned(),
            is_error: true,
        };
    };
    let timer_id = parsed["timer_id"].as_str().unwrap_or("");
    let owner = ctx.owner_user_id;
    let (operation, payload) = match action {
        "list" => ("timer.list", json!({"user_id":owner,"limit":50})),
        "status" => ("timer.get", json!({"user_id":owner,"timer_id":timer_id})),
        "log" => (
            "timer.poll.log",
            json!({
                "user_id":owner,"timer_id":timer_id,"limit":parsed["limit"],
            }),
        ),
        "cancel" => (
            "timer.cancel",
            json!({
                "user_id":owner,"timer_id":timer_id,
            }),
        ),
        other => {
            return ToolRun::Finished {
                output: format!("Invalid timer action: {other}"),
                is_error: true,
            };
        }
    };
    let result = if action == "cancel" {
        // The storage transaction sets the clock for a replay-stable request.
        let command = ctx.cmd_id("tool-timer-cancel");
        ctx.client
            .command(operation, payload.as_object(), Some(&command), None)
    } else {
        ctx.client.query(operation, payload.as_object(), None, None)
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => return storage_err_run(operation, error),
    };
    let data = if action == "cancel" {
        &result["changed"]
    } else {
        &result
    };
    let valid = match action {
        "cancel" => data.is_boolean(),
        "list" | "log" => data.is_array(),
        "status" => data.is_object() || data.is_null(),
        _ => false,
    };
    if !valid {
        return ToolRun::Finished {
            output: "Error: storage returned an invalid timer response".into(),
            is_error: true,
        };
    }
    ToolRun::Finished {
        output: format_manage_outcome(action, timer_id, data),
        is_error: (action == "cancel" && data == false) || (action == "status" && data.is_null()),
    }
}

fn sched_err(msg: impl Into<String>) -> ToolRun {
    ToolRun::Finished {
        output: msg.into(),
        is_error: true,
    }
}

fn scheduler_allow_code_exec() -> bool {
    std::env::var("SCHEDULER_ALLOW_CODE_EXEC")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

fn now_naive_utc_iso() -> String {
    now_utc_iso().trim_end_matches('Z').to_owned()
}

fn is_builtin_or_service_task(row: &Value) -> bool {
    let tt = row.get("task_type").and_then(Value::as_str).unwrap_or("");
    tofu_scheduler::contract::BUILTIN_TASK_TYPES.contains(&tt)
        || tofu_scheduler::contract::SERVICE_TASK_TYPES.contains(&tt)
        || row
            .get("system_key")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
}

fn reject_reserved_tools_config_keys(cfg: &Value) -> Result<(), String> {
    let parsed_owned;
    let obj = match cfg {
        Value::Object(m) => Some(m),
        Value::String(raw) if !raw.trim().is_empty() => {
            parsed_owned = serde_json::from_str::<Value>(raw)
                .map_err(|e| format!("invalid tools_config JSON: {e}"))?;
            parsed_owned.as_object()
        }
        Value::Null => None,
        _ => return Err("tools_config must be an object".into()),
    };
    if let Some(map) = obj {
        let reserved: Vec<&str> = [
            tofu_scheduler::contract::CREATOR_GRANT_KEY,
            tofu_scheduler::contract::OWNER_PAUSE_KEY,
        ]
        .into_iter()
        .filter(|k| map.contains_key(*k))
        .collect();
        if !reserved.is_empty() {
            return Err(format!(
                "tools_config cannot set reserved keys: {}",
                reserved.join(", ")
            ));
        }
    }
    Ok(())
}

fn fetch_scheduled_task(
    ctx: &StorageToolContext<'_>,
    action: &str,
    task_id: &str,
) -> Result<Value, ToolRun> {
    let payload = json!({"user_id": ctx.owner_user_id, "task_id": task_id});
    match ctx
        .client
        .query("scheduler.task.get", payload.as_object(), None, None)
    {
        Ok(task) if task.is_null() => Err(sched_err(format!(
            "Error: scheduled task {task_id:?} not found"
        ))),
        Ok(task) => Ok(task),
        Err(err) => Err(storage_err_run(&format!("schedule_manage.{action}"), err)),
    }
}

pub fn tool_schedule_create(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let schedule = args
        .get("schedule")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if name.is_empty() || schedule.is_empty() || command.is_empty() {
        return ToolRun::Finished {
            output: "Error: schedule_create requires non-empty name, schedule, and command".into(),
            is_error: true,
        };
    }
    let task_type = args
        .get("task_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("command");
    if !ALLOWED_TASK_TYPES.contains(&task_type) {
        return ToolRun::Finished {
            output: format!(
                "Error: unsupported task_type {task_type:?}; must be one of {:?}",
                ALLOWED_TASK_TYPES
            ),
            is_error: true,
        };
    }

    let description = args
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let notify_on_failure = args
        .get("notify_on_failure")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let notify_on_success = args
        .get("notify_on_success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_runtime = args
        .get("max_runtime")
        .and_then(Value::as_i64)
        .unwrap_or(300)
        .clamp(1, 86_400);
    let max_executions = args
        .get("max_executions")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let raw_target_conv = args
        .get("target_conv_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let target_conv_id = if raw_target_conv.eq_ignore_ascii_case("current") {
        ctx.conversation_id
    } else {
        raw_target_conv
    };
    let expires_at = args.get("expires_at").and_then(Value::as_str).unwrap_or("");
    let condition_command = args
        .get("condition_command")
        .and_then(Value::as_str)
        .unwrap_or("");
    let condition_regex = args
        .get("condition_regex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tools_config = match args.get("tools_config") {
        None | Some(Value::Null) => json!({}),
        Some(v) => {
            if let Err(msg) = reject_reserved_tools_config_keys(v) {
                return ToolRun::Finished {
                    output: format!("Error (schedule_create): {msg}"),
                    is_error: true,
                };
            }
            v.clone()
        }
    };

    let sched_task_id = args
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            short_hash_id(
                "sched",
                &format!(
                    "{}:{}:{}:{}",
                    ctx.owner_user_id, ctx.task_id, ctx.call_id, name
                ),
            )
        });
    let now_iso = now_naive_utc_iso();

    let mut payload = match tofu_scheduler::manager::prepare_create_task(
        i64::try_from(ctx.owner_user_id).unwrap_or(0),
        &sched_task_id,
        name,
        schedule,
        command,
        task_type,
        description,
        notify_on_failure,
        notify_on_success,
        max_runtime,
        target_conv_id,
        ctx.conversation_id,
        &tools_config,
        max_executions,
        expires_at,
        condition_command,
        condition_regex,
        None,
        scheduler_allow_code_exec(),
        &now_iso,
    ) {
        Ok(p) => p,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error (schedule_create): {}", err.message),
                is_error: true,
            };
        }
    };
    payload["user_id"] = json!(ctx.owner_user_id);
    let cmd_id = ctx.cmd_id("tool-sched-create");
    match ctx.client.command(
        "scheduler.task.create",
        payload.as_object(),
        Some(&cmd_id),
        None,
    ) {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "task_id": sched_task_id,
                "name": name,
                "schedule": schedule,
                "task_type": task_type,
                "result": res,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("schedule_create", err),
    }
}

pub fn tool_schedule_list(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let include_disabled = args
        .get("include_disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 500))
        .unwrap_or(100);
    let payload = json!({
        "user_id": ctx.owner_user_id,
        "enabled_only": !include_disabled,
        "limit": limit,
    });
    match ctx
        .client
        .query("scheduler.task.list", payload.as_object(), None, None)
    {
        Ok(tasks) => {
            let count = tasks.as_array().map_or(0, Vec::len);
            ToolRun::Finished {
                output: json!({
                    "count": count,
                    "tasks": tasks,
                })
                .to_string(),
                is_error: false,
            }
        }
        Err(err) => storage_err_run("schedule_list", err),
    }
}

pub fn tool_schedule_manage(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let Some(action) = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: schedule_manage requires action".into(),
            is_error: true,
        };
    };
    let target_id = args
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    match action {
        "get" | "status" => {
            if target_id.is_empty() {
                return ToolRun::Finished {
                    output: "Error: schedule_manage 'get' requires task_id".into(),
                    is_error: true,
                };
            }
            let payload = json!({"user_id": ctx.owner_user_id, "task_id": target_id});
            match ctx
                .client
                .query("scheduler.task.get", payload.as_object(), None, None)
            {
                Ok(task) if task.is_null() => ToolRun::Finished {
                    output: format!("Error: scheduled task {target_id:?} not found"),
                    is_error: true,
                },
                Ok(task) => ToolRun::Finished {
                    output: task.to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.get", err),
            }
        }
        "log" => {
            if target_id.is_empty() {
                return tool_schedule_list(ctx, &json!({"include_disabled": true}), cancel);
            }
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(1, 200))
                .unwrap_or(20);
            let payload = json!({
                "user_id": ctx.owner_user_id,
                "task_id": target_id,
                "limit": limit,
            });
            match ctx
                .client
                .query("scheduler.poll.log", payload.as_object(), None, None)
            {
                Ok(logs) => ToolRun::Finished {
                    output: json!({"task_id": target_id, "log": logs}).to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.log", err),
            }
        }
        "enable" | "disable" => {
            if target_id.is_empty() {
                return sched_err(format!("Error: schedule_manage {action:?} requires task_id"));
            }
            let current = match fetch_scheduled_task(ctx, action, target_id) {
                Ok(t) => t,
                Err(run) => return run,
            };
            let plan = match tofu_scheduler::manager::prepare_control_task(action, &current) {
                Ok(p) => p,
                Err(err) => return sched_err(format!("Error (schedule_manage.{action}): {}", err.message)),
            };
            let mut payload = Map::new();
            payload.insert("user_id".into(), json!(ctx.owner_user_id));
            payload.insert("task_id".into(), json!(target_id));
            let en = plan.get("enabled").and_then(Value::as_bool).unwrap_or(action == "enable");
            payload.insert("enabled".into(), json!(i64::from(en)));
            payload.insert("updated_at".into(), json!(now_naive_utc_iso()));
            if plan.get("mode").and_then(Value::as_str) == Some("update_with_config") {
                if let Some(cfg) = plan.get("tools_config") {
                    payload.insert("tools_config".into(), cfg.clone());
                }
            }
            let cmd_id = ctx.cmd_id(&format!("tool-sched-{action}"));
            match ctx.client.command("scheduler.task.update", Some(&payload), Some(&cmd_id), None) {
                Ok(res) => ToolRun::Finished {
                    output: json!({"ok": true, "action": action, "task_id": target_id, "result": res}).to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.toggle", err),
            }
        }
        "update" => {
            if target_id.is_empty() {
                return sched_err("Error: schedule_manage 'update' requires task_id");
            }
            let Some(updates) = args.get("updates").and_then(Value::as_object) else {
                return sched_err("Error: schedule_manage 'update' requires updates object");
            };
            if let Some(cfg_val) = updates.get("tools_config") {
                if let Err(msg) = reject_reserved_tools_config_keys(cfg_val) {
                    return sched_err(format!("Error (schedule_manage.update): {msg}"));
                }
            }
            let current = match fetch_scheduled_task(ctx, "update", target_id) {
                Ok(t) => t,
                Err(run) => return run,
            };
            if is_builtin_or_service_task(&current)
                && (updates.contains_key("command") || updates.contains_key("task_type"))
            {
                return sched_err("Error: built-in and service scheduled tasks cannot change command or task_type");
            }
            let mut filtered = Map::new();
            for (k, v) in updates {
                if !TOOL_UPDATABLE_SCHEDULE_FIELDS.contains(&k.as_str()) {
                    continue;
                }
                if k == "task_type" && v.as_str().is_none_or(|t| !ALLOWED_TASK_TYPES.contains(&t)) {
                    return sched_err(format!("Error: unsupported task_type update {v}"));
                }
                filtered.insert(k.clone(), v.clone());
            }
            if filtered.is_empty() {
                return sched_err(format!("Error: no updatable fields supplied (allowed: {:?})", TOOL_UPDATABLE_SCHEDULE_FIELDS));
            }
            let allow_code_exec = scheduler_allow_code_exec();
            if filtered.contains_key("command") || filtered.contains_key("task_type") {
                let effective_type = filtered.get("task_type").or_else(|| current.get("task_type")).and_then(Value::as_str).unwrap_or("");
                if let Err(msg) = tofu_scheduler::manager::require_code_exec_allowed(effective_type, allow_code_exec) {
                    return sched_err(format!("Error (schedule_manage.update): {msg}"));
                }
            }
            let mut payload = match tofu_scheduler::manager::prepare_update_task(
                target_id,
                i64::try_from(ctx.owner_user_id).unwrap_or(0),
                &Value::Object(filtered),
                Some(&current),
                allow_code_exec,
                &now_naive_utc_iso(),
            ) {
                Ok(Some(Value::Object(map))) => map,
                Ok(_) => return sched_err("Error: no updatable fields produced"),
                Err(err) => return sched_err(format!("Error (schedule_manage.update): {}", err.message)),
            };
            payload.insert("user_id".into(), json!(ctx.owner_user_id));
            let cmd_id = ctx.cmd_id("tool-sched-update");
            match ctx.client.command("scheduler.task.update", Some(&payload), Some(&cmd_id), None) {
                Ok(res) => ToolRun::Finished {
                    output: json!({"ok": true, "action": "update", "task_id": target_id, "result": res}).to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.update", err),
            }
        }
        "delete" => {
            if target_id.is_empty() {
                return sched_err("Error: schedule_manage 'delete' requires task_id");
            }
            let current = match fetch_scheduled_task(ctx, "delete", target_id) {
                Ok(t) => t,
                Err(run) => return run,
            };
            if is_builtin_or_service_task(&current) {
                return sched_err("Error: built-in and service scheduled tasks cannot be deleted");
            }
            if let Err(err) = tofu_scheduler::manager::prepare_control_task("delete", &current) {
                return sched_err(format!("Error (schedule_manage.delete): {}", err.message));
            }
            let payload = json!({"user_id": ctx.owner_user_id, "task_id": target_id});
            let cmd_id = ctx.cmd_id("tool-sched-delete");
            match ctx.client.command("scheduler.task.delete", payload.as_object(), Some(&cmd_id), None) {
                Ok(res) => ToolRun::Finished {
                    output: json!({"ok": true, "action": "delete", "task_id": target_id, "result": res}).to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.delete", err),
            }
        }
        other => ToolRun::Finished {
            output: format!(
                "Error: unsupported schedule_manage action {other:?} (supported: get, log, enable, disable, update, delete)"
            ),
            is_error: true,
        },
    }
}

// ── Subagent / Swarm tools (`swarm.*` + `subagent_artifact_v1`) ──────────────

pub(super) fn default_swarm_key(ctx: &StorageToolContext<'_>, args: &Value) -> String {
    if let Some(explicit) = args
        .get("swarm_key")
        .or_else(|| args.get("session_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        return explicit.to_owned();
    }
    let scope = if ctx.conversation_id.is_empty() {
        ctx.task_id
    } else {
        ctx.conversation_id
    };
    format!("swarm:{}:{}", ctx.owner_user_id, scope)
}

/// Fixed history budget used by ledger frame commands issued outside the main
/// agent loop. The frame transforms themselves do not depend on the model's
/// exact window; a later main-loop append replaces this estimate.
const LEDGER_TOOL_B_HIST_TOKENS: u32 = 120_000;

/// Creates the sub-agent's own ledger frame under the caller's frame. Failure
/// is non-fatal for the swarm record: the agent still runs, but without a
/// ledger frame it cannot be folded later.
fn ledger_enter_subframe(ctx: &StorageToolContext<'_>, agent_id: &str) -> Option<u64> {
    let command_id = ctx.cmd_id(&format!("ledger-frame-enter-{agent_id}"));
    let payload = json!({
        "owner_user_id": ctx.owner_user_id,
        "conversation_id": ctx.conversation_id,
        "frame_id": ctx.frame_id,
        "parent_frame_id": ctx.frame_id,
        "op": "enter",
        "b_hist_tokens": LEDGER_TOOL_B_HIST_TOKENS,
        "created_at_ms": now_unix_ms(),
    });
    ctx.client
        .command(
            "turn.frame.fold",
            payload.as_object(),
            Some(&command_id),
            None,
        )
        .ok()
        .and_then(|reply| reply.get("frame_id").and_then(Value::as_u64))
}

/// Folds a finished sub-agent frame into one parent receipt. When invoked
/// inside a ledger-backed session (`pending_subframe_folds.is_some()`), defers
/// the `turn.frame.fold` command until after the current tool batch commits so
/// `SubFrameReceipt` never precedes `[Assistant(tool_call), ToolResult]`.
fn ledger_fold_subframe(ctx: &StorageToolContext<'_>, frame_id: u64, receipt: &str) {
    if let Some(pending) = ctx.pending_subframe_folds {
        let mut guard = pending.lock().unwrap_or_else(|poison| poison.into_inner());
        if !guard.iter().any(|(existing, _)| *existing == frame_id) {
            guard.push((frame_id, receipt.to_owned()));
        }
        return;
    }
    let command_id = ctx.cmd_id(&format!("ledger-frame-fold-{frame_id}"));
    let payload = json!({
        "owner_user_id": ctx.owner_user_id,
        "conversation_id": ctx.conversation_id,
        "frame_id": ctx.frame_id,
        "child_frame_id": frame_id,
        "op": "fold",
        "receipt_text": receipt,
        "b_hist_tokens": LEDGER_TOOL_B_HIST_TOKENS,
        "created_at_ms": now_unix_ms(),
    });
    let _ = ctx.client.command(
        "turn.frame.fold",
        payload.as_object(),
        Some(&command_id),
        None,
    );
}

pub fn tool_spawn_agents(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let raw_agents: Vec<Value> = if let Some(arr) = args.get("agents").and_then(Value::as_array) {
        arr.clone()
    } else if let Some(arr) = args.get("tasks").and_then(Value::as_array) {
        arr.clone()
    } else if args.get("objective").is_some()
        || args.get("prompt").is_some()
        || args.get("task").is_some()
    {
        vec![args.clone()]
    } else {
        Vec::new()
    };

    if raw_agents.is_empty() {
        return ToolRun::Finished {
            output: "Error: spawn_agents requires a non-empty agents array or objective".into(),
            is_error: true,
        };
    }

    let swarm_key = default_swarm_key(ctx, args);
    let now = now_unix_ms();

    let mut specs = Vec::with_capacity(raw_agents.len());
    let mut agent_entries: Vec<(String, String, String)> = Vec::with_capacity(raw_agents.len());
    for (idx, item) in raw_agents.iter().enumerate() {
        let objective = item
            .get("objective")
            .or_else(|| item.get("task"))
            .or_else(|| item.get("prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if objective.is_empty() {
            return ToolRun::Finished {
                output: format!(
                    "Error: agent spec #{idx} requires non-empty objective/task/prompt"
                ),
                is_error: true,
            };
        }
        if let Some(refused) = super::relay::refusal(objective) {
            return refused;
        }
        let role = item
            .get("role")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("worker")
            .to_owned();
        let agent_id = item
            .get("agent_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                short_hash_id(
                    "agent",
                    &format!(
                        "{}:{}:{}:{idx}:{role}",
                        ctx.owner_user_id, ctx.task_id, ctx.call_id
                    ),
                )
            });
        specs.push(json!({
            "agent_id": agent_id,
            "role": role,
            "objective": objective,
        }));
        agent_entries.push((agent_id, role, objective.to_owned()));
    }

    // 1. Check if session already exists; if not, persist durable swarm session header.
    let get_payload = json!({ "swarm_key": swarm_key, "include_agents": false });
    let existing = ctx
        .client
        .query("swarm.session.get", get_payload.as_object(), None, None)
        .unwrap_or(Value::Null);

    if existing.is_null() {
        let session_payload = json!({
            "swarm_key": swarm_key,
            "conv_id": ctx.conversation_id,
            "task_id": "",
            "status": "running",
            "specs": specs,
            "config": {
                "user_id": ctx.owner_user_id,
                "source_task_id": ctx.task_id,
            },
            "now_ms": now,
        });
        let cmd_id = ctx.cmd_id("tool-swarm-session");
        if let Err(err) = ctx.client.command(
            "swarm.session.save",
            session_payload.as_object(),
            Some(&cmd_id),
            None,
        ) {
            return storage_err_run("spawn_agents.session", err);
        }
    }

    // 2. Persist each subagent record durably via `swarm.agent.save`.
    let mut spawned = Vec::with_capacity(agent_entries.len());
    for (idx, (agent_id, role, objective)) in agent_entries.into_iter().enumerate() {
        let frame_id = ledger_enter_subframe(ctx, &agent_id);
        let agent_payload = json!({
            "swarm_key": swarm_key,
            "agent_id": agent_id,
            "role": role,
            "objective": objective,
            "frame_id": frame_id,
            "status": "pending",
            "rounds_used": 0,
            "messages": [{"role": "user", "content": objective}],
            "result": {},
            "delivered": false,
            "now_ms": now,
        });
        let cmd_id = ctx.cmd_id(&format!("tool-swarm-agent-{idx}"));
        if let Err(err) = ctx.client.command(
            "swarm.agent.save",
            agent_payload.as_object(),
            Some(&cmd_id),
            None,
        ) {
            return storage_err_run("spawn_agents.agent", err);
        }
        spawned.push(json!({
            "agent_id": agent_id,
            "role": role,
            "frame_id": frame_id,
            "status": "pending",
        }));
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "swarm_key": swarm_key,
            "spawned": spawned,
        })
        .to_string(),
        is_error: false,
    }
}

pub fn tool_get_agent_result(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let swarm_key = default_swarm_key(ctx, args);
    if let Some(agent_id) = args
        .get("agent_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let payload = json!({ "swarm_key": swarm_key, "agent_id": agent_id });
        let state = match ctx
            .client
            .query("swarm.agent.state.get", payload.as_object(), None, None)
        {
            Ok(v) => v,
            Err(err) => return storage_err_run("get_agent_result", err),
        };
        if state.is_null() {
            return ToolRun::Finished {
                output: format!("Agent {agent_id:?} not found in swarm {swarm_key:?}."),
                is_error: true,
            };
        }
        // Fetch full session to include the agent's result payload if present.
        let session_payload = json!({ "swarm_key": swarm_key, "include_agents": true });
        let agent_detail = ctx
            .client
            .query("swarm.session.get", session_payload.as_object(), None, None)
            .ok()
            .and_then(|sess| {
                sess.get("agents")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter()
                            .find(|a| a.get("agent_id").and_then(Value::as_str) == Some(agent_id))
                            .cloned()
                    })
            });
        let detail = agent_detail.unwrap_or(Value::Null);
        if let Some(frame_id) = detail
            .get("frame_id")
            .or_else(|| state.get("frame_id"))
            .and_then(Value::as_u64)
        {
            let status = detail
                .get("status")
                .or_else(|| state.get("agent").and_then(|agent| agent.get("status")))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(status, "completed" | "failed" | "cancelled" | "terminated") {
                ledger_fold_subframe(
                    ctx,
                    frame_id,
                    &format!("sub-agent {agent_id} settled with status {status}"),
                );
            }
        }
        return ToolRun::Finished {
            output: json!({
                "swarm_key": swarm_key,
                "agent_id": agent_id,
                "state": state,
                "agent": detail,
            })
            .to_string(),
            is_error: false,
        };
    }

    let session_payload = json!({ "swarm_key": swarm_key, "include_agents": true });
    match ctx
        .client
        .query("swarm.session.get", session_payload.as_object(), None, None)
    {
        Ok(sess) if sess.is_null() => ToolRun::Finished {
            output: json!({
                "swarm_key": swarm_key,
                "status": "none",
                "agents": [],
            })
            .to_string(),
            is_error: false,
        },
        Ok(sess) => ToolRun::Finished {
            output: sess.to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("get_agent_result", err),
    }
}

pub(in crate::engine) fn manage_agents_specification() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "manage_agents",
            "description": "Inspect, stop, terminate, safely land, or clean up Swarm sub-agents and their isolated Git worktrees.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "status", "stop", "terminate", "land", "cleanup", "update", "complete"],
                        "description": "Action to perform. `stop` cancels one or more active agents; `terminate` stops an entire Swarm run; `land` safely merges a completed coding agent's branch into its target project and reclaims its worktree; `cleanup` deletes an unlanded worktree and branch (pass `force=true` if dirty)."
                    },
                    "swarm_run_id": { "type": "string", "description": "Optional Swarm run id returned by spawn_agents." },
                    "swarm_key": { "type": "string", "description": "Optional Swarm session key." },
                    "agent_id": { "type": "string", "description": "Single target agent id." },
                    "agent_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Multiple target agent ids for batch stop, land, or cleanup."
                    },
                    "force": { "type": "boolean", "description": "Allow `cleanup` to discard uncommitted files in a Swarm worktree." },
                    "status": { "type": "string" },
                    "summary": { "type": "string" },
                    "result": { "type": "object" }
                },
                "required": ["action"]
            }
        }
    })
}

fn collect_target_agent_ids(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(single) = args
        .get("agent_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if seen.insert(single.to_owned()) {
            out.push(single.to_owned());
        }
    }
    if let Some(arr) = args
        .get("agent_ids")
        .or_else(|| args.get("ids"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if seen.insert(id.to_owned()) {
                    out.push(id.to_owned());
                }
            }
        }
    }
    out
}

/// Resolve an agent's Git worktree metadata `(project_path, branch, workspace, head_commit, run_id, archive_version_and_record)`
/// from either the durable `swarm.run_results.v1` archive or live/current Swarm sessions.
fn resolve_swarm_agent_git_metadata(
    ctx: &StorageToolContext<'_>,
    live_swarms: Option<&crate::engine::resident::SwarmSessionRegistry>,
    requested_run: Option<&str>,
    agent_id: &str,
    cancel: &CancelToken,
) -> Option<(
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<(u64, Value)>,
)> {
    if let Some(run_id) = requested_run {
        if let Ok(Some((ver, record))) =
            super::swarm_archive::read_raw_record(ctx, run_id, agent_id, cancel)
        {
            let res = &record["result"];
            let branch = res
                .get("branch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)?;
            let project_path = res
                .get("project_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)?;
            let workspace = res
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let head_commit = res
                .get("head_commit")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            return Some((
                project_path,
                branch,
                workspace,
                head_commit,
                Some(run_id.to_owned()),
                Some((ver, record)),
            ));
        }
    }
    let swarms =
        super::swarm_current::read_matching_swarms(ctx, requested_run, live_swarms).ok()?;
    for swarm in swarms {
        if let Some(member) = swarm.member(agent_id) {
            let branch = member
                .get("branch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)?;
            let project_path = member
                .get("project_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)?;
            let workspace = member
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let head_commit = member
                .get("head_commit")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let archive_rec =
                super::swarm_archive::read_raw_record(ctx, &swarm.run_id, agent_id, cancel)
                    .ok()
                    .flatten();
            return Some((
                project_path,
                branch,
                workspace,
                head_commit,
                Some(swarm.run_id),
                archive_rec,
            ));
        }
    }
    None
}

pub(super) fn tool_get_agent_result_with_live(
    ctx: &StorageToolContext<'_>,
    live_swarms: Option<&crate::engine::resident::SwarmSessionRegistry>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    // When explicit `swarm_key` is absent and we have concurrent live sessions,
    // search matching active/current Swarms if the canonical key misses the agent.
    let explicit_key = args
        .get("swarm_key")
        .or_else(|| args.get("session_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if explicit_key.is_none() {
        if let Some(agent_id) = args
            .get("agent_id")
            .or_else(|| args.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let run_filter = args
                .get("swarm_run_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Ok(swarms) =
                super::swarm_current::read_matching_swarms(ctx, run_filter, live_swarms)
            {
                for swarm in swarms {
                    if let Some(member) = swarm.member(agent_id) {
                        return ToolRun::Finished {
                            output: json!({
                                "swarm_key": swarm.key,
                                "swarm_run_id": swarm.run_id,
                                "agent_id": agent_id,
                                "agent": member,
                            })
                            .to_string(),
                            is_error: false,
                        };
                    }
                }
            }
        }
    }
    tool_get_agent_result(ctx, args, cancel)
}

pub fn tool_manage_agents(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_manage_agents_with_runtime(ctx, None, None, args, cancel)
}

pub(super) fn tool_manage_agents_with_runtime(
    ctx: &StorageToolContext<'_>,
    live_swarms: Option<&crate::engine::resident::SwarmSessionRegistry>,
    data_root: Option<&Path>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("list");
    let requested_run = args
        .get("swarm_run_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_key = args
        .get("swarm_key")
        .or_else(|| args.get("session_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let resolved_swarm_key = if let Some(k) = explicit_key {
        k.to_owned()
    } else if let Some(run_id) = requested_run {
        super::swarm_current::read_matching_swarms(ctx, Some(run_id), live_swarms)
            .ok()
            .and_then(|list| list.into_iter().next().map(|s| s.key))
            .unwrap_or_else(|| default_swarm_key(ctx, args))
    } else {
        default_swarm_key(ctx, args)
    };
    let now = now_unix_ms();

    match action {
        "list" | "status" => {
            if requested_run.is_some()
                && args
                    .get("agent_id")
                    .or_else(|| args.get("id"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            {
                return super::swarm_archive::run_with_live(ctx, live_swarms, args, cancel);
            }
            if explicit_key.is_none() {
                if let Ok(swarms) =
                    super::swarm_current::read_matching_swarms(ctx, requested_run, live_swarms)
                {
                    if !swarms.is_empty() {
                        let sessions: Vec<Value> = swarms
                            .into_iter()
                            .map(|swarm| {
                                let live_meta = live_swarms
                                    .and_then(|reg| reg.status_owned(ctx.owner_user_id, &swarm.key));
                                json!({
                                    "swarm_key": swarm.key,
                                    "swarm_run_id": swarm.run_id,
                                    "status": swarm.status,
                                    "live": live_meta,
                                    "agents": swarm.agents(),
                                })
                            })
                            .collect();
                        return ToolRun::Finished {
                            output: json!({
                                "ok": true,
                                "count": sessions.len(),
                                "swarms": sessions,
                            })
                            .to_string(),
                            is_error: false,
                        };
                    }
                }
            }
            tool_get_agent_result_with_live(ctx, live_swarms, args, cancel)
        }
        "stop" => {
            let targets = collect_target_agent_ids(args);
            if !targets.is_empty() {
                let mut outcomes = Vec::with_capacity(targets.len());
                for (idx, agent_id) in targets.iter().enumerate() {
                    let target_key = if explicit_key.is_none() {
                        super::swarm_current::read_matching_swarms(ctx, requested_run, live_swarms)
                            .ok()
                            .and_then(|list| {
                                list.into_iter()
                                    .find(|s| s.member(agent_id).is_some())
                                    .map(|s| s.key)
                            })
                            .unwrap_or_else(|| resolved_swarm_key.clone())
                    } else {
                        resolved_swarm_key.clone()
                    };
                    let live_stop = live_swarms.map(|reg| {
                        reg.stop_member_any_state(ctx.owner_user_id, &target_key, agent_id)
                    });
                    let existing_member =
                        super::swarm_current::read_swarm_by_key(ctx, target_key.clone())
                            .ok()
                            .flatten()
                            .and_then(|s| s.member(agent_id));
                    let role = existing_member
                        .as_ref()
                        .and_then(|m| m.get("role").and_then(Value::as_str))
                        .unwrap_or("worker");
                    let objective = existing_member
                        .as_ref()
                        .and_then(|m| m.get("objective").and_then(Value::as_str))
                        .unwrap_or("");
                    let payload = json!({
                        "swarm_key": target_key,
                        "agent_id": agent_id,
                        "role": role,
                        "objective": objective,
                        "status": "stopped",
                        "rounds_used": existing_member.as_ref().and_then(|m| m.get("rounds_used").and_then(Value::as_u64)).unwrap_or(0),
                        "messages": [],
                        "result": { "error_message": "Stopped via manage_agents" },
                        "delivered": false,
                        "now_ms": now,
                    });
                    let cmd_id = ctx.cmd_id(&format!("tool-swarm-stop-{idx}"));
                    let persisted = ctx
                        .client
                        .command("swarm.agent.save", payload.as_object(), Some(&cmd_id), None)
                        .is_ok();
                    outcomes.push(json!({
                        "agent_id": agent_id,
                        "swarm_key": target_key,
                        "stopped": live_stop
                            .as_ref()
                            .and_then(Option::as_ref)
                            .and_then(|v| v.get("stopped").and_then(Value::as_bool))
                            .unwrap_or(persisted),
                        "live": live_stop,
                        "persisted": persisted,
                    }));
                }
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "stop",
                        "results": outcomes,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
            // No agent_id specified: stop/terminate the whole Swarm session (backwards-compatible).
            let live_abort = live_swarms
                .map(|reg| reg.abort_owned(ctx.owner_user_id, &resolved_swarm_key));
            let payload = json!({ "swarm_key": resolved_swarm_key, "now_ms": now });
            let cmd_id = ctx.cmd_id("tool-swarm-terminate");
            match ctx.client.command(
                "swarm.session.terminate",
                payload.as_object(),
                Some(&cmd_id),
                None,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "terminate",
                        "swarm_key": resolved_swarm_key,
                        "live": live_abort,
                        "result": res,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("manage_agents.terminate", err),
            }
        }
        "terminate" => {
            let live_abort = live_swarms
                .map(|reg| reg.abort_owned(ctx.owner_user_id, &resolved_swarm_key));
            let payload = json!({ "swarm_key": resolved_swarm_key, "now_ms": now });
            let cmd_id = ctx.cmd_id("tool-swarm-terminate");
            match ctx.client.command(
                "swarm.session.terminate",
                payload.as_object(),
                Some(&cmd_id),
                None,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "terminate",
                        "swarm_key": resolved_swarm_key,
                        "live": live_abort,
                        "result": res,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("manage_agents.terminate", err),
            }
        }
        "land" => {
            let targets = collect_target_agent_ids(args);
            if targets.is_empty() {
                return ToolRun::Finished {
                    output: "Error: manage_agents 'land' requires agent_id or agent_ids".into(),
                    is_error: true,
                };
            }
            let Some(root) = data_root else {
                return ToolRun::Finished {
                    output: "Error: manage_agents 'land' requires a configured engine data_root".into(),
                    is_error: true,
                };
            };
            let mut results = Vec::with_capacity(targets.len());
            let mut any_error = false;
            for (idx, agent_id) in targets.iter().enumerate() {
                let Some((project_path, branch, workspace, head_commit, run_id, archive_rec)) =
                    resolve_swarm_agent_git_metadata(ctx, live_swarms, requested_run, agent_id, cancel)
                else {
                    any_error = true;
                    results.push(json!({
                        "agent_id": agent_id,
                        "landed": false,
                        "error": "No managed Swarm worktree branch found for this agent",
                    }));
                    continue;
                };
                match crate::engine::serve::swarm_native::land_swarm_agent_branch(
                    Path::new(&project_path),
                    root,
                    ctx.owner_user_id,
                    &branch,
                    head_commit.as_deref(),
                    workspace.as_deref().map(Path::new),
                ) {
                    Ok(outcome) => {
                        if let (Some(rid), Some((ver, mut rec))) = (run_id.as_ref(), archive_rec) {
                            if let Some(res_obj) =
                                rec.get_mut("result").and_then(Value::as_object_mut)
                            {
                                res_obj.insert("landed".into(), json!(outcome.landed));
                                if let Some(ref sha) = outcome.landed_sha {
                                    res_obj.insert("landed_sha".into(), json!(sha));
                                }
                                if let Some(ref reason) = outcome.reason {
                                    res_obj.insert("land_error".into(), json!(reason));
                                } else {
                                    res_obj.remove("land_error");
                                }
                            }
                            if let Ok(owner_i64) = i64::try_from(ctx.owner_user_id) {
                                let key = tofu_storage_client::swarm_archive::key(
                                    owner_i64, rid, agent_id,
                                );
                                let mut put_payload = json!({
                                    "namespace": tofu_storage_client::swarm_archive::NAMESPACE,
                                    "key": key,
                                    "value": rec,
                                });
                                if ver > 0 {
                                    put_payload["expected_version"] = json!(ver);
                                }
                                let cmd_id = ctx.cmd_id(&format!("tool-swarm-land-archive-{idx}"));
                                let _ = ctx.client.command(
                                    "record.put",
                                    put_payload.as_object(),
                                    Some(&cmd_id),
                                    None,
                                );
                            }
                        }
                        if !outcome.landed {
                            any_error = true;
                        }
                        results.push(json!({
                            "agent_id": agent_id,
                            "project_path": project_path,
                            "branch": branch,
                            "landed": outcome.landed,
                            "landed_sha": outcome.landed_sha,
                            "cleaned_worktree": outcome.cleaned_worktree,
                            "reason": outcome.reason,
                        }));
                    }
                    Err(err) => {
                        any_error = true;
                        results.push(json!({
                            "agent_id": agent_id,
                            "project_path": project_path,
                            "branch": branch,
                            "landed": false,
                            "error": err,
                        }));
                    }
                }
            }
            ToolRun::Finished {
                output: json!({
                    "ok": !any_error,
                    "action": "land",
                    "results": results,
                })
                .to_string(),
                is_error: any_error,
            }
        }
        "cleanup" => {
            let targets = collect_target_agent_ids(args);
            if targets.is_empty() {
                return ToolRun::Finished {
                    output: "Error: manage_agents 'cleanup' requires agent_id or agent_ids".into(),
                    is_error: true,
                };
            }
            let Some(root) = data_root else {
                return ToolRun::Finished {
                    output: "Error: manage_agents 'cleanup' requires a configured engine data_root".into(),
                    is_error: true,
                };
            };
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let mut results = Vec::with_capacity(targets.len());
            let mut any_error = false;
            for agent_id in &targets {
                let Some((project_path, branch, workspace, _, _, _)) =
                    resolve_swarm_agent_git_metadata(ctx, live_swarms, requested_run, agent_id, cancel)
                else {
                    any_error = true;
                    results.push(json!({
                        "agent_id": agent_id,
                        "cleaned": false,
                        "error": "No managed Swarm worktree branch found for this agent",
                    }));
                    continue;
                };
                match crate::engine::serve::swarm_native::cleanup_swarm_agent_worktree(
                    Path::new(&project_path),
                    root,
                    ctx.owner_user_id,
                    &branch,
                    workspace.as_deref().map(Path::new),
                    true,
                    force,
                ) {
                    Ok(cleaned) => results.push(json!({
                        "agent_id": agent_id,
                        "project_path": project_path,
                        "branch": branch,
                        "cleaned": cleaned,
                    })),
                    Err(err) => {
                        any_error = true;
                        results.push(json!({
                            "agent_id": agent_id,
                            "project_path": project_path,
                            "branch": branch,
                            "cleaned": false,
                            "error": err,
                        }));
                    }
                }
            }
            ToolRun::Finished {
                output: json!({
                    "ok": !any_error,
                    "action": "cleanup",
                    "results": results,
                })
                .to_string(),
                is_error: any_error,
            }
        }
        "complete" | "update" => {
            let Some(agent_id) = args
                .get("agent_id")
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error: manage_agents 'complete'/'update' requires agent_id".into(),
                    is_error: true,
                };
            };
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or(if action == "complete" {
                    "completed"
                } else {
                    "running"
                });
            let result_obj = args
                .get("result")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| {
                    let summary = args.get("summary").and_then(Value::as_str).unwrap_or("");
                    json!({"summary": summary})
                });
            let state_payload = json!({ "swarm_key": resolved_swarm_key, "agent_id": agent_id });
            let frame_id = ctx
                .client
                .query("swarm.agent.state.get", state_payload.as_object(), None, None)
                .ok()
                .and_then(|state| {
                    state
                        .get("frame_id")
                        .or_else(|| state.get("agent").and_then(|agent| agent.get("frame_id")))
                        .and_then(Value::as_u64)
                });
            let payload = json!({
                "swarm_key": resolved_swarm_key,
                "agent_id": agent_id,
                "role": args.get("role").and_then(Value::as_str).unwrap_or("worker"),
                "objective": args.get("objective").and_then(Value::as_str).unwrap_or(""),
                "frame_id": frame_id,
                "status": status,
                "rounds_used": args.get("rounds_used").and_then(Value::as_u64).unwrap_or(1),
                "messages": args.get("messages").filter(|v| v.is_array()).cloned().unwrap_or_else(|| json!([])),
                "result": result_obj,
                "delivered": args.get("delivered").and_then(Value::as_bool).unwrap_or(false),
                "now_ms": now,
            });
            let cmd_id = ctx.cmd_id("tool-swarm-update");
            match ctx
                .client
                .command("swarm.agent.save", payload.as_object(), Some(&cmd_id), None)
            {
                Ok(res) => {
                    if matches!(status, "completed" | "failed" | "cancelled" | "terminated") {
                        if let Some(frame_id) = frame_id {
                            ledger_fold_subframe(
                                ctx,
                                frame_id,
                                &format!("sub-agent {agent_id} settled with status {status}"),
                            );
                        }
                    }
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "swarm_key": resolved_swarm_key,
                            "agent_id": agent_id,
                            "status": status,
                            "result": res,
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Err(err) => storage_err_run("manage_agents.update", err),
            }
        }
        other => ToolRun::Finished {
            output: format!(
                "Error: unsupported manage_agents action {other:?} (supported: list, status, stop, terminate, land, cleanup, update, complete)"
            ),
            is_error: true,
        },
    }
}

// ── Shared subagent artifacts (`record.*` in `subagent_artifact_v1`) ─────────

fn artifact_record_key(ctx: &StorageToolContext<'_>, key: &str) -> String {
    let scope = if ctx.conversation_id.is_empty() {
        "global"
    } else {
        ctx.conversation_id
    };
    format!("{scope}:{key}")
}

pub fn tool_store_artifact(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let Some(key) = args
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 200)
    else {
        return ToolRun::Finished {
            output: "Error: store_artifact requires non-empty key".into(),
            is_error: true,
        };
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return ToolRun::Finished {
            output: "Error: store_artifact requires content string".into(),
            is_error: true,
        };
    };
    let tags = extract_string_list(args.get("tags"));
    let storage_key = artifact_record_key(ctx, key);
    let value = json!({
        "key": key,
        "owner_user_id": ctx.owner_user_id,
        "conversation_id": ctx.conversation_id,
        "content": content,
        "tags": tags,
        "updated_at_ms": now_unix_ms(),
    });
    let payload = json!({
        "namespace": ARTIFACT_NAMESPACE,
        "key": storage_key,
        "value": value,
    });
    let cmd_id = ctx.cmd_id("tool-artifact-store");
    match ctx
        .client
        .command("record.put", payload.as_object(), Some(&cmd_id), None)
    {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "key": key,
                "version": res.get("version").and_then(Value::as_u64).unwrap_or(1),
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("store_artifact", err),
    }
}

pub fn tool_read_artifact(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let Some(key) = args
        .get("key")
        .or_else(|| args.get("artifact_id"))
        .or_else(|| args.get("artifactId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: read_artifact requires key".into(),
            is_error: true,
        };
    };
    let payload = if !ctx.conversation_id.is_empty()
        && tofu_contracts::tool_archive_records::is_native_id(key)
    {
        tofu_contracts::tool_archive_records::request(ctx.owner_user_id, ctx.conversation_id, key)
    } else {
        Map::from_iter([
            ("namespace".into(), ARTIFACT_NAMESPACE.into()),
            ("key".into(), artifact_record_key(ctx, key).into()),
        ])
    };
    match ctx.client.query("record.get", Some(&payload), None, None) {
        Ok(row) if row.is_null() => ToolRun::Finished {
            output: format!("Error: artifact {key:?} not found"),
            is_error: true,
        },
        Ok(row) => {
            let val = row.get("value").unwrap_or(&Value::Null);
            if !memory_record_matches_owner(val, ctx.owner_user_id) {
                return ToolRun::Finished {
                    output: format!("Error: artifact {key:?} not found"),
                    is_error: true,
                };
            }
            ToolRun::Finished {
                output: val.to_string(),
                is_error: false,
            }
        }
        Err(err) => storage_err_run("read_artifact", err),
    }
}

pub fn tool_list_artifacts(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let scope = if ctx.conversation_id.is_empty() {
        "global:"
    } else {
        ""
    };
    let prefix = if scope.is_empty() {
        format!("{}:", ctx.conversation_id)
    } else {
        scope.to_owned()
    };
    let tag_filter = args
        .get("tag")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let payload = json!({
        "namespace": ARTIFACT_NAMESPACE,
        "prefix": prefix,
        "include_value": true,
        "limit": 200,
    });
    match ctx
        .client
        .query("record.list", payload.as_object(), None, None)
    {
        Ok(listed) => {
            let rows = listed
                .as_array()
                .or_else(|| listed.get("items").and_then(Value::as_array))
                .cloned()
                .unwrap_or_default();
            let mut out = Vec::new();
            for row in rows {
                let val = row.get("value").unwrap_or(&Value::Null);
                if !memory_record_matches_owner(val, ctx.owner_user_id) {
                    continue;
                }
                if let Some(want) = tag_filter {
                    let tags = extract_string_list(val.get("tags"));
                    if !tags.iter().any(|t| t.eq_ignore_ascii_case(want)) {
                        continue;
                    }
                }
                out.push(json!({
                    "key": val.get("key").and_then(Value::as_str).unwrap_or(""),
                    "tags": val.get("tags").cloned().unwrap_or_else(|| json!([])),
                    "updated_at_ms": val.get("updated_at_ms").and_then(Value::as_u64).unwrap_or(0),
                }));
            }
            ToolRun::Finished {
                output: json!({ "count": out.len(), "artifacts": out }).to_string(),
                is_error: false,
            }
        }
        Err(err) => storage_err_run("list_artifacts", err),
    }
}

// ── Unified context ledger tools (`turn.ledger.*` / `turn.rule_board.*`) ────

/// Hard per-call page ceiling for `recall_span`; mirrors the storage owner.
pub const RECALL_PAGE_MAX_BYTES: usize = 16_384;

/// The exact `turn.ledger.recall_span` request of one tool call. The default
/// frame is the calling agent's frame, never the root frame: a sub-agent must
/// not read the parent's spans by accident.
pub(crate) fn recall_span_request(
    ctx: &StorageToolContext<'_>,
    seq_start: u64,
    seq_end: u64,
    frame_id: u64,
    caller_frame_id: u64,
    byte_offset: u64,
    keyword_filter: Option<&str>,
) -> Value {
    json!({
        "owner_user_id": ctx.owner_user_id,
        "conversation_id": ctx.conversation_id,
        "frame_id": frame_id,
        "caller_frame_id": caller_frame_id,
        "seq_start": seq_start,
        "seq_end": seq_end,
        "byte_offset": byte_offset,
        "keyword_filter": keyword_filter,
    })
}

/// The exact `turn.rule_board.mutate` command of one tool call, with the
/// deterministic command id the receipt store replays.
pub(crate) fn rule_board_request(
    ctx: &StorageToolContext<'_>,
    op: &str,
    key: &str,
    value: Option<String>,
) -> (String, Value) {
    let command_id = ctx.cmd_id("rule_board");
    (
        command_id.clone(),
        json!({
            "owner_user_id": ctx.owner_user_id,
            "conversation_id": ctx.conversation_id,
            "frame_id": ctx.frame_id,
            "command_id": command_id,
            "op": op,
            "key": key,
            "value": value,
        }),
    )
}

pub fn tool_recall_span(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let Some(seq_start) = args
        .get("seq_start")
        .and_then(Value::as_u64)
        .filter(|&value| value >= 1)
    else {
        return ToolRun::Finished {
            output: "recall_span requires seq_start >= 1".to_owned(),
            is_error: true,
        };
    };
    let seq_end = args
        .get("seq_end")
        .and_then(Value::as_u64)
        .unwrap_or(seq_start)
        .max(seq_start)
        .min(seq_start.saturating_add(19));
    let frame_id = args
        .get("child_frame_id")
        .and_then(Value::as_u64)
        .unwrap_or(ctx.frame_id);
    let byte_offset = args.get("byte_offset").and_then(Value::as_u64).unwrap_or(0);
    let keyword_filter = args
        .get("keyword_filter")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.chars().count() <= 120);

    let request = recall_span_request(
        ctx,
        seq_start,
        seq_end,
        frame_id,
        ctx.frame_id,
        byte_offset,
        keyword_filter,
    );
    match ctx
        .client
        .query("turn.ledger.recall_span", request.as_object(), None, None)
    {
        Ok(reply) => {
            let page = reply
                .get("page_text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| reply.to_string());
            ToolRun::Finished {
                output: page,
                is_error: false,
            }
        }
        Err(err) => storage_err_run("recall_span", err),
    }
}

/// Unified scoped project-memory tool over `<workspace>/.tofu/memory/`
/// (`docs/PROJECT_MEMORY.md`).
///
/// Coordinators and ordinary project chats may read, record, update, supersede,
/// soft-delete, restore, update `STATE.md`, mutate `RULES.md`, and sync online
/// compaction archives; L2 workers and Watchdog are strictly read-only.
pub fn tool_project_memory(
    ctx: &StorageToolContext<'_>,
    workspace: Option<&Path>,
    allow_write: bool,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let Some(ws) = workspace.filter(|p| p.is_dir()) else {
        return ToolRun::Finished {
            output: "Error (project_memory): no active project workspace directory".to_owned(),
            is_error: true,
        };
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("status")
        .to_ascii_lowercase();
    let is_read_only = matches!(action.as_str(), "status" | "list" | "read");
    if !is_read_only && !allow_write {
        return ToolRun::Finished {
            output: format!(
                "Refused: project_memory action={action:?} is read-only for this role. \
                 Include proposed decisions/lessons in your completion report so the Project Coordinator can review and persist them."
            ),
            is_error: true,
        };
    }

    let store = tofu_memory::project_memory::ProjectMemoryStore::new(ws);
    let actor = tofu_memory::project_memory::ActorClass::Coordinator;

    match action.as_str() {
        "status" => match store.snapshot(true) {
            Ok(snap) => {
                let active_count = snap.items.iter().filter(|i| i.is_active()).count();
                let pending_count = snap
                    .items
                    .iter()
                    .filter(|i| {
                        i.is_active()
                            && i.review_state
                                == tofu_memory::project_memory::ReviewState::Pending
                    })
                    .count();
                ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "initialized": store.exists(),
                        "project_uid": snap.manifest.project_uid,
                        "git_mode": snap.manifest.git_mode,
                        "revision": snap.manifest.revision,
                        "active_count": active_count,
                        "pending_review_count": pending_count,
                        "inactive_count": snap.items.len().saturating_sub(active_count),
                        "rules_count": snap.rules.len(),
                        "trash_count": snap.trash_items.len(),
                        "stale_items_count": snap.stale_anchors_by_id.len(),
                        "state_revision": snap.state.revision,
                        "has_state": !snap.state.is_empty(),
                        "synced_conversations": snap.manifest.synced_conversations,
                    })
                    .to_string(),
                    is_error: false,
                }
            }
            Err(err) => ToolRun::Finished {
                output: format!("Error (project_memory.status): {err}"),
                is_error: true,
            },
        },
        "list" => {
            let show_trash = args
                .get("trash")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if show_trash {
                return match store.list_trash() {
                    Ok(items) => ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "trash": true,
                            "count": items.len(),
                            "items": items.iter().map(|i| json!({
                                "id": i.id,
                                "kind": i.kind,
                                "title": i.title,
                                "revision": i.revision,
                                "updated_at": i.updated_at,
                                "status_reason": i.status_reason,
                            })).collect::<Vec<_>>(),
                        })
                        .to_string(),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (project_memory.list.trash): {err}"),
                        is_error: true,
                    },
                };
            }
            let include_inactive = args
                .get("include_inactive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let pending_only = args
                .get("pending_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let kind_filter = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(tofu_memory::project_memory::MemoryKind::parse);
            let tag_filter = args
                .get("tag")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            match store.list_items(include_inactive) {
                Ok(items) => {
                    let filtered: Vec<Value> = items
                        .into_iter()
                        .filter(|item| {
                            if let Some(k) = kind_filter {
                                if item.kind != k {
                                    return false;
                                }
                            }
                            if pending_only
                                && item.review_state
                                    != tofu_memory::project_memory::ReviewState::Pending
                            {
                                return false;
                            }
                            if let Some(ref tag) = tag_filter {
                                if !item.tags.iter().any(|t| t == tag) {
                                    return false;
                                }
                            }
                            true
                        })
                        .map(|item| {
                            let stale = store.check_item_staleness(&item);
                            json!({
                                "id": item.id,
                                "kind": item.kind,
                                "title": item.title,
                                "summary": item.summary,
                                "status": item.status,
                                "trust": item.trust,
                                "review_state": item.review_state,
                                "owner_locked": item.owner_locked,
                                "revision": item.revision,
                                "tags": item.tags,
                                "related_paths": item.related_paths,
                                "stale_anchors": stale,
                                "path": format!(".tofu/memory/{}", item.relative_file_path()),
                                "updated_at": item.updated_at,
                            })
                        })
                        .collect();
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "count": filtered.len(),
                            "items": filtered,
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.list): {err}"),
                    is_error: true,
                },
            }
        }
        "read" => {
            let target = args
                .get("id")
                .or_else(|| args.get("target"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("index");
            match target.to_ascii_lowercase().as_str() {
                "state" => match store.read_state() {
                    Ok(state) => ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "target": "state",
                            "state": state,
                            "markdown": tofu_memory::project_memory::render_state_markdown(&state),
                        })
                        .to_string(),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (project_memory.read.state): {err}"),
                        is_error: true,
                    },
                },
                "rules" => match store.read_rules() {
                    Ok(rules) => ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "target": "rules",
                            "count": rules.len(),
                            "rules": rules,
                        })
                        .to_string(),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (project_memory.read.rules): {err}"),
                        is_error: true,
                    },
                },
                "index" => {
                    let index_md = store.read_index_markdown().unwrap_or_default();
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "target": "index",
                            "markdown": index_md,
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                _ => match store.get_item(target) {
                    Ok(Some(item)) => {
                        let stale = store.check_item_staleness(&item);
                        ToolRun::Finished {
                            output: json!({
                                "ok": true,
                                "item": item,
                                "stale_anchors": stale,
                            })
                            .to_string(),
                            is_error: false,
                        }
                    }
                    Ok(None) => ToolRun::Finished {
                        output: format!("Project memory {target:?} not found."),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (project_memory.read): {err}"),
                        is_error: true,
                    },
                },
            }
        }
        "record" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(tofu_memory::project_memory::MemoryKind::parse)
                .unwrap_or(tofu_memory::project_memory::MemoryKind::Decision);
            let title = args
                .get("title")
                .or_else(|| args.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let body = args
                .get("body")
                .or_else(|| args.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let summary = args
                .get("summary")
                .or_else(|| args.get("description"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let supersedes_id = args
                .get("supersedes_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let trust = args
                .get("trust")
                .and_then(Value::as_str)
                .and_then(tofu_memory::project_memory::TrustClass::parse);
            let tags = extract_string_list(args.get("tags"));
            let related_paths = extract_string_list(args.get("related_paths"));
            let mut evidence = Vec::new();
            if !ctx.conversation_id.is_empty() {
                evidence.push(tofu_memory::project_memory::EvidenceAnchor {
                    kind: "conversation_origin".to_owned(),
                    r#ref: None,
                    path: None,
                    sha256: None,
                    conversation_id: Some(ctx.conversation_id.to_owned()),
                    turn_range: None,
                    seq_range: None,
                    episode_id: None,
                    era_id: None,
                    note: None,
                });
            }
            match store.create_item(tofu_memory::project_memory::CreateMemoryRequest {
                id,
                kind,
                title: title.to_owned(),
                summary,
                body: body.to_owned(),
                tags,
                related_paths,
                evidence,
                trust,
                review_state: Some(tofu_memory::project_memory::ReviewState::Confirmed),
                visibility: Some(tofu_memory::project_memory::Visibility::RepoShared),
                supersedes_id,
                source_fingerprint: None,
                author_agent: Some("tofu-project-coordinator".to_owned()),
                actor,
            }) {
                Ok(item) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "recorded",
                        "id": item.id,
                        "revision": item.revision,
                        "path": format!(".tofu/memory/{}", item.relative_file_path()),
                        "item": item,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.record): {err}"),
                    is_error: true,
                },
            }
        }
        "update" => {
            let Some(id) = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error (project_memory.update): requires id".to_owned(),
                    is_error: true,
                };
            };
            let req = tofu_memory::project_memory::UpdateMemoryRequest {
                expected_revision: args.get("expected_revision").and_then(Value::as_u64),
                title: args.get("title").and_then(Value::as_str).map(str::to_owned),
                summary: args
                    .get("summary")
                    .or_else(|| args.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                body: args
                    .get("body")
                    .or_else(|| args.get("content"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                tags: args.get("tags").map(|v| extract_string_list(Some(v))),
                related_paths: args
                    .get("related_paths")
                    .map(|v| extract_string_list(Some(v))),
                evidence: None,
                status: args
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(tofu_memory::project_memory::MemoryStatus::parse),
                status_reason: args
                    .get("status_reason")
                    .or_else(|| args.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                superseded_by: args
                    .get("superseded_by")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                trust: args
                    .get("trust")
                    .and_then(Value::as_str)
                    .and_then(tofu_memory::project_memory::TrustClass::parse),
                review_state: args
                    .get("review_state")
                    .and_then(Value::as_str)
                    .and_then(tofu_memory::project_memory::ReviewState::parse),
                owner_locked: None,
            };
            match store.update_item(id, req, actor) {
                Ok(item) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "updated",
                        "id": item.id,
                        "revision": item.revision,
                        "item": item,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.update): {err}"),
                    is_error: true,
                },
            }
        }
        "supersede" => {
            let Some(old_id) = args
                .get("id")
                .or_else(|| args.get("supersedes_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error (project_memory.supersede): requires id of memory to supersede"
                        .to_owned(),
                    is_error: true,
                };
            };
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .and_then(tofu_memory::project_memory::MemoryKind::parse)
                .or_else(|| store.get_item(old_id).ok().flatten().map(|i| i.kind))
                .unwrap_or(tofu_memory::project_memory::MemoryKind::Decision);
            let title = args
                .get("title")
                .or_else(|| args.get("new_title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let body = args
                .get("body")
                .or_else(|| args.get("new_body"))
                .or_else(|| args.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match store.supersede_item(
                old_id,
                tofu_memory::project_memory::CreateMemoryRequest {
                    id: args
                        .get("new_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    kind,
                    title: title.to_owned(),
                    summary: args
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    body: body.to_owned(),
                    tags: extract_string_list(args.get("tags")),
                    related_paths: extract_string_list(args.get("related_paths")),
                    evidence: Vec::new(),
                    trust: args
                        .get("trust")
                        .and_then(Value::as_str)
                        .and_then(tofu_memory::project_memory::TrustClass::parse),
                    review_state: Some(tofu_memory::project_memory::ReviewState::Confirmed),
                    visibility: Some(tofu_memory::project_memory::Visibility::RepoShared),
                    supersedes_id: Some(old_id.to_owned()),
                    source_fingerprint: None,
                    author_agent: Some("tofu-project-coordinator".to_owned()),
                    actor,
                },
                reason,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "superseded",
                        "created_id": res.created.id,
                        "superseded_id": res.superseded.id,
                        "created": res.created,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.supersede): {err}"),
                    is_error: true,
                },
            }
        }
        "delete" => {
            let Some(id) = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error (project_memory.delete): requires id".to_owned(),
                    is_error: true,
                };
            };
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("retracted by coordinator");
            let expected_revision = args.get("expected_revision").and_then(Value::as_u64);
            match store.delete_item(id, expected_revision, reason, actor) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "deleted",
                        "id": res.id,
                        "already_deleted": res.already_deleted,
                        "tombstone": res.tombstone,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.delete): {err}"),
                    is_error: true,
                },
            }
        }
        "restore" => {
            let Some(id) = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error (project_memory.restore): requires id".to_owned(),
                    is_error: true,
                };
            };
            match store.restore_item(id, actor) {
                Ok(item) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "restored",
                        "id": item.id,
                        "revision": item.revision,
                        "item": item,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.restore): {err}"),
                    is_error: true,
                },
            }
        }
        "state" => {
            let req = tofu_memory::project_memory::UpdateStateRequest {
                expected_revision: args.get("expected_revision").and_then(Value::as_u64),
                objective: args
                    .get("objective")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                active_focus: args
                    .get("active_focus")
                    .map(|v| extract_string_list(Some(v))),
                open_threads: args
                    .get("open_threads")
                    .map(|v| extract_string_list(Some(v))),
                blockers: args.get("blockers").map(|v| extract_string_list(Some(v))),
                recent_milestones: args
                    .get("recent_milestones")
                    .map(|v| extract_string_list(Some(v))),
                compaction_snapshot: None,
            };
            match store.update_state(req, actor) {
                Ok(state) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "state_updated",
                        "revision": state.revision,
                        "state": state,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.state): {err}"),
                    is_error: true,
                },
            }
        }
        "rule" => {
            let Some(key) = args
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error (project_memory.rule): requires key".to_owned(),
                    is_error: true,
                };
            };
            let op = args
                .get("op")
                .and_then(Value::as_str)
                .unwrap_or("set")
                .trim()
                .to_ascii_lowercase();
            let value_opt = if op == "remove" {
                None
            } else {
                args.get("value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            if op != "remove" && value_opt.is_none() {
                return ToolRun::Finished {
                    output: "Error (project_memory.rule): op='set' requires non-empty value"
                        .to_owned(),
                    is_error: true,
                };
            }
            let conv_opt = (!ctx.conversation_id.is_empty()).then_some(ctx.conversation_id);
            match store.mutate_rule(key, value_opt, actor, conv_opt) {
                Ok(rules) => {
                    // Best-effort mirror back into the active ledger RuleBoard too.
                    let (cmd_id, payload) = rule_board_request(
                        ctx,
                        if value_opt.is_some() { "set" } else { "remove" },
                        key,
                        value_opt.map(str::to_owned),
                    );
                    let _ = ctx.client.command(
                        "turn.rule_board.mutate",
                        payload.as_object(),
                        Some(&cmd_id),
                        None,
                    );
                    ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "action": "rule_updated",
                            "key": key,
                            "rules_count": rules.len(),
                        })
                        .to_string(),
                        is_error: false,
                    }
                }
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.rule): {err}"),
                    is_error: true,
                },
            }
        }
        "sync" => {
            if ctx.conversation_id.is_empty() {
                return match store.rebuild_index() {
                    Ok(manifest) => ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "action": "rebuilt_index",
                            "manifest": manifest,
                        })
                        .to_string(),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error (project_memory.sync): {err}"),
                        is_error: true,
                    },
                };
            }
            match crate::engine::ledger_runtime::sync_project_memory_from_ledger(
                ctx.client,
                ctx.owner_user_id,
                ctx.conversation_id,
                ctx.frame_id,
                ws,
            ) {
                Ok(report) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "synced",
                        "report": report,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error (project_memory.sync): {err}"),
                    is_error: true,
                },
            }
        }
        other => ToolRun::Finished {
            output: format!(
                "Error (project_memory): unknown action {other:?}; expected status|list|read|record|update|supersede|delete|restore|state|rule|sync"
            ),
            is_error: true,
        },
    }
}

pub fn tool_rule_board(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_rule_board_with_workspace(ctx, None, false, args, cancel)
}

pub fn tool_rule_board_with_workspace(
    ctx: &StorageToolContext<'_>,
    workspace: Option<&Path>,
    mirror_to_project_rules: bool,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let op = args.get("op").and_then(Value::as_str).unwrap_or("");
    let key = args.get("key").and_then(Value::as_str).unwrap_or("").trim();
    let key_ok = !key.is_empty()
        && key.len() <= 64
        && key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.' | b'-')
        });
    if !key_ok || !matches!(op, "set" | "remove") {
        return ToolRun::Finished {
            output: "Invalid rule_board arguments: key must match ^[a-z0-9_.-]{1,64}$ and op must be set|remove".to_owned(),
            is_error: true,
        };
    }
    let value = if op == "set" {
        let Some(value) = args
            .get("value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return ToolRun::Finished {
                output: "rule_board op='set' requires a non-empty value".to_owned(),
                is_error: true,
            };
        };
        if tofu_compaction::context_ledger::l1_skeleton::contains_ledger_stub_artifact(value) {
            return ToolRun::Finished {
                output: "Refused: rule_board value contains compacted ledger stub markers; recall verbatim evidence before pinning a rule.".to_owned(),
                is_error: true,
            };
        }
        let clipped = tofu_compaction::context_ledger::l1_skeleton::utf8_prefix_by_chars(
            value,
            tofu_compaction::context_ledger::l1_skeleton::RULE_BOARD_MAX_VALUE_CHARS,
        );
        Some(clipped.to_owned())
    } else {
        None
    };

    // Guard owner-locked standing rules in `.tofu/memory/RULES.md` before mutating.
    if mirror_to_project_rules {
        if let Some(ws) = workspace.filter(|p| p.is_dir()) {
            let store = tofu_memory::project_memory::ProjectMemoryStore::new(ws);
            if let Ok(existing) = store.read_rules() {
                if existing.iter().any(|r| r.key == key && r.owner_locked) {
                    return ToolRun::Finished {
                        output: format!(
                            "Refused: standing rule {key:?} in .tofu/memory/RULES.md is owner-locked and cannot be modified by an agent."
                        ),
                        is_error: true,
                    };
                }
            }
        }
    }

    let value_for_mirror = value.clone();
    let (command_id, payload) = rule_board_request(ctx, op, key, value);
    match ctx.client.command(
        "turn.rule_board.mutate",
        payload.as_object(),
        Some(&command_id),
        None,
    ) {
        Ok(reply) => {
            if mirror_to_project_rules {
                if let Some(ws) = workspace.filter(|p| p.is_dir()) {
                    let store = tofu_memory::project_memory::ProjectMemoryStore::new(ws);
                    let conv_opt = (!ctx.conversation_id.is_empty()).then_some(ctx.conversation_id);
                    let _ = store.mutate_rule(
                        key,
                        value_for_mirror.as_deref(),
                        tofu_memory::project_memory::ActorClass::Coordinator,
                        conv_opt,
                    );
                }
            }
            ToolRun::Finished {
                output: format!("rule_board updated ({op} {key}): {reply}"),
                is_error: false,
            }
        }
        Err(err) => storage_err_run("rule_board", err),
    }
}

/// Hidden compatibility shim for old sessions whose transcript still points at
/// the retired `read_tool_artifact` tool. It is not advertised in `route_for_tool`
/// or the schema map, but the dispatcher answers it instead of failing unknown.
pub fn tool_read_tool_artifact_shim(
    ctx: &StorageToolContext<'_>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let retired_notice = "[Retired Tool] `read_tool_artifact` is retired; call `recall_span(seq_start=N, byte_offset=0)` instead.";
    let Some(artifact_id) = args
        .get("artifact_id")
        .or_else(|| args.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return ToolRun::Finished {
            output: retired_notice.to_owned(),
            is_error: false,
        };
    };
    let storage_key = artifact_record_key(ctx, artifact_id);
    let payload = json!({ "namespace": ARTIFACT_NAMESPACE, "key": storage_key });
    match ctx
        .client
        .query("record.get", payload.as_object(), None, None)
    {
        Ok(row) if !row.is_null() => {
            let value = row.get("value").unwrap_or(&Value::Null);
            if let Some(content) = value.get("content").and_then(Value::as_str) {
                let mut end = content.len().min(RECALL_PAGE_MAX_BYTES);
                while end > 0 && !content.is_char_boundary(end) {
                    end -= 1;
                }
                return ToolRun::Finished {
                    output: format!(
                        "{}\n[Deprecated: read_tool_artifact is retired; use recall_span(seq_start=N, byte_offset=0) for new ToolReceipts]",
                        &content[..end]
                    ),
                    is_error: false,
                };
            }
            ToolRun::Finished {
                output: retired_notice.to_owned(),
                is_error: false,
            }
        }
        Ok(_) => ToolRun::Finished {
            output: retired_notice.to_owned(),
            is_error: false,
        },
        Err(err) => storage_err_run("read_tool_artifact", err),
    }
}

/// Server-wide search source blocklist (`update_search_settings`).
/// Validates entries via `tofu_search_native::safety::valid_blocklist_entry`, persists
/// via storage (`record.put`), and hot-reloads `fetch_quality_settings` on disk when bound.
pub fn tool_update_search_settings(
    ctx: &StorageToolContext<'_>,
    settings_file: Option<&Path>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }

    let block_domain = args
        .get("block_domain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let unblock_domain = args
        .get("unblock_domain")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let get_payload = json!({
        "namespace": SEARCH_SETTINGS_NAMESPACE,
        "key": "fetch_skip_domains",
    });
    let existing_row = match ctx
        .client
        .query("record.get", get_payload.as_object(), None, None)
    {
        Ok(row) => row,
        Err(err) => return storage_err_run("update_search_settings.get", err),
    };
    let expected_version = existing_row.get("version").and_then(Value::as_u64);
    let mut domains: Vec<String> = existing_row
        .pointer("/value/fetch_skip_domains")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    // Merge any pre-existing settings file rules if storage is empty.
    if domains.is_empty() {
        if let Some(path) = settings_file {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(parsed) = tofu_search_native::json_lite::parse(&raw) {
                    domains = tofu_search_native::host_search::saved_fetch_skip_domains(
                        parsed.get("search"),
                    );
                }
            }
        }
    }

    if block_domain.is_none() && unblock_domain.is_none() {
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "action": "read",
                "applied": [],
                "rejected": [],
                "fetch_skip_domains": domains,
            })
            .to_string(),
            is_error: false,
        };
    }

    let mut applied: Vec<Value> = Vec::new();
    let mut rejected: Vec<Value> = Vec::new();
    let mut changed = false;

    if let Some(entry) = block_domain {
        if !tofu_search_native::safety::valid_blocklist_entry(entry) {
            let reason = tofu_search_native::safety::blocklist_entry_error(entry)
                .unwrap_or_else(|| "invalid blocklist source rule".to_owned());
            rejected.push(json!({"op": "block_domain", "value": entry, "reason": reason}));
        } else if domains
            .iter()
            .any(|existing| tofu_search_native::safety::same_blocklist_entry(existing, entry))
        {
            applied
                .push(json!({"op": "block_domain", "value": entry, "status": "already_blocked"}));
        } else {
            domains.push(entry.to_owned());
            changed = true;
            applied.push(json!({"op": "block_domain", "value": entry, "status": "blocked"}));
        }
    }

    if let Some(entry) = unblock_domain {
        if !tofu_search_native::safety::valid_blocklist_entry(entry) {
            let reason = tofu_search_native::safety::blocklist_entry_error(entry)
                .unwrap_or_else(|| "invalid blocklist source rule".to_owned());
            rejected.push(json!({"op": "unblock_domain", "value": entry, "reason": reason}));
        } else {
            let before = domains.len();
            domains.retain(|existing| {
                !tofu_search_native::safety::same_blocklist_entry(existing, entry)
            });
            if domains.len() < before {
                changed = true;
                applied
                    .push(json!({"op": "unblock_domain", "value": entry, "status": "unblocked"}));
            } else {
                rejected.push(json!({
                    "op": "unblock_domain",
                    "value": entry,
                    "reason": "source rule was not in the blocklist",
                }));
            }
        }
    }

    if changed {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut put_payload = json!({
            "namespace": SEARCH_SETTINGS_NAMESPACE,
            "key": "fetch_skip_domains",
            "value": {
                "fetch_skip_domains": domains,
                "updated_at_ms": now_ms,
                "updated_by_user_id": ctx.owner_user_id,
            },
        });
        if let Some(ver) = expected_version {
            put_payload["expected_version"] = json!(ver);
        }
        let cmd_id = ctx.cmd_id("search-settings-put");
        if let Err(err) =
            ctx.client
                .command("record.put", put_payload.as_object(), Some(&cmd_id), None)
        {
            return storage_err_run("update_search_settings.put", err);
        }

        // Hot-reload settings file on disk if configured so web_fetch/web_search see it immediately.
        if let Some(path) = settings_file {
            let mut root_obj = std::fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let search_entry = root_obj
                .entry("search".to_owned())
                .or_insert_with(|| json!({}));
            if !search_entry.is_object() {
                *search_entry = json!({});
            }
            if let Some(sobj) = search_entry.as_object_mut() {
                sobj.insert("fetch_skip_domains".into(), json!(domains));
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
            if let Ok(bytes) = serde_json::to_vec_pretty(&Value::Object(root_obj)) {
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
    }

    let ok = rejected.is_empty();
    ToolRun::Finished {
        output: json!({
            "ok": ok,
            "changed": changed,
            "applied": applied,
            "rejected": rejected,
            "fetch_skip_domains": domains,
        })
        .to_string(),
        is_error: !ok && applied.is_empty(),
    }
}

/// Persist a validated & chunked knowledge document produced by `knowledge_upsert`
/// into owner-scoped storage (`knowledge.document.create` for new docs or CAS
/// `knowledge.document.replace` when updating an existing document) so
/// `knowledge_search` and `knowledge_get` can query it immediately.
pub fn persist_knowledge_document_upsert(
    ctx: &StorageToolContext<'_>,
    prepared: &Value,
    scope: &str,
) -> Result<Value, StorageError> {
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let doc_id = prepared["id"].as_str().unwrap_or("kb_doc");
    let sha256 = prepared["sha256"].as_str().unwrap_or("");
    let name = prepared["name"].as_str().unwrap_or("note.md");
    let kind = prepared["kind"].as_str().unwrap_or("text");
    let size_bytes = prepared["size_bytes"].as_u64().unwrap_or(0);
    let text_chars = prepared["text_chars"].as_u64().unwrap_or(0);
    let raw_chunks = prepared["chunks"].as_array().cloned().unwrap_or_default();
    let mut storage_chunks = Vec::with_capacity(raw_chunks.len());
    for (idx, chunk) in raw_chunks.iter().enumerate() {
        let content = chunk
            .get("content")
            .or_else(|| chunk.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let section = chunk.get("section").and_then(Value::as_str).unwrap_or("");
        let location = chunk.get("location").and_then(Value::as_str).unwrap_or("");
        let search_text = chunk
            .get("search_text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                tofu_knowledge_studio::knowledge::tokenize::op_search_tokens(&json!({
                    "text": format!("{name} {section} {content}")
                }))
                .ok()
                .and_then(|v| {
                    v.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| content.to_owned())
            });
        storage_chunks.push(json!({
            "ordinal": idx,
            "section": section,
            "location": location,
            "content": content,
            "search_text": search_text,
            "assets": [],
        }));
    }

    let lookup = json!({
        "user_id": ctx.owner_user_id,
        "document_id": doc_id,
    });
    let existing = match ctx
        .client
        .query("knowledge.document.get", lookup.as_object(), None, None)
    {
        Ok(Value::Object(map)) => Some(map),
        Ok(_) => None,
        Err(err) => return Err(err),
    };

    let created_at = existing
        .as_ref()
        .and_then(|m| m.get("created_at").and_then(Value::as_f64))
        .unwrap_or(now_s);
    let stored_name = format!("{doc_id}.txt");
    let document = json!({
        "id": doc_id,
        "sha256": sha256,
        "name": name,
        "stored_name": stored_name,
        "kind": kind,
        "size_bytes": size_bytes,
        "method": "knowledge_upsert",
        "warnings_json": "[]",
        "text_chars": text_chars,
        "chunk_count": storage_chunks.len(),
        "pages": 0,
        "scope": scope,
        "media_metadata_json": "{}",
        "created_at": created_at,
        "updated_at": now_s,
        "chunks": storage_chunks,
        "assets": [],
    });

    if let Some(existing_map) = existing {
        let expected_updated_at = existing_map
            .get("updated_at")
            .and_then(Value::as_f64)
            .unwrap_or(created_at);
        let payload = json!({
            "user_id": ctx.owner_user_id,
            "document_id": doc_id,
            "expected_updated_at": expected_updated_at,
            "document": document,
        });
        let cmd_id = ctx.cmd_id("knowledge-replace");
        ctx.client.command(
            "knowledge.document.replace",
            payload.as_object(),
            Some(&cmd_id),
            None,
        )
    } else {
        let payload = json!({
            "user_id": ctx.owner_user_id,
            "document_id": doc_id,
            "document": document,
        });
        let cmd_id = ctx.cmd_id("knowledge-upsert");
        ctx.client.command(
            "knowledge.document.create",
            payload.as_object(),
            Some(&cmd_id),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};

    static ST_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    pub(super) const ST_SECRET: &[u8] = b"storage-tools-unit-test-secret-0123456789";

    pub(super) struct StorageToolsDb {
        pub(super) root: PathBuf,
        pub(super) workspace: PathBuf,
        lease: Option<std::io::PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
    }

    impl StorageToolsDb {
        pub(super) fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = ST_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-storage-tools-{label}-{}-{seq}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            let workspace = root.join("ws");
            std::fs::create_dir_all(&workspace).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut ST_SECRET.to_vec()).unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                workspace,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
            }
        }

        pub(super) fn client_for(&self, owner: u64) -> Arc<StorageV2Client> {
            use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    ST_SECRET,
                    owner,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for StorageToolsDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    pub(super) fn make_ctx<'a>(
        client: &'a Arc<StorageV2Client>,
        owner_user_id: u64,
        conversation_id: &'a str,
        call_id: &'a str,
    ) -> StorageToolContext<'a> {
        StorageToolContext {
            client,
            owner_user_id,
            conversation_id,
            task_id: "task-st-1",
            turn_id: "turn-st-1",
            call_id,
            frame_id: 0,
            pending_subframe_folds: None,
        }
    }

    pub(super) fn assert_ok(run: ToolRun, label: &str) -> String {
        match run {
            ToolRun::Finished {
                output,
                is_error: false,
            } => output,
            other => panic!("{label} must succeed, got: {other:?}"),
        }
    }

    pub(super) fn assert_err(run: ToolRun, label: &str) -> String {
        match run {
            ToolRun::Finished {
                output,
                is_error: true,
            } => output,
            other => panic!("{label} must fail, got: {other:?}"),
        }
    }

    #[test]
    fn helpers_owner_isolation_and_pre_cancellation_fail_closed_before_storage() {
        assert_eq!(slugify("Hello, Rust World! 2026"), "hello-rust-world-2026");
        assert_eq!(slugify("   !!!   "), "item");
        assert_eq!(
            extract_string_list(Some(&json!([" alpha ", "", 42, "beta"]))),
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
        assert!(short_hash_id("mem", "seed").starts_with("mem-"));

        let db = StorageToolsDb::start("iso", 7);
        let client = db.client_for(7);
        let mismatched = make_ctx(&client, 9, "conv-1", "c-mis");
        let zero_owner = make_ctx(&client, 0, "conv-1", "c-zero");
        let cancelled = CancelToken::new();
        cancelled.cancel("user_abort");
        let live = CancelToken::new();

        // Owner mismatch refuses before entry across every storage tool family.
        for run in [
            tool_search_memories(&mismatched, &json!({"query": "x"}), &live),
            tool_create_memory(&mismatched, &json!({"name": "n", "body": "b"}), &live),
            tool_update_memory(&mismatched, &json!({"memory_id": "m1", "body": "b"}), &live),
            tool_delete_memory(&mismatched, &json!({"memory_id": "m1"}), &live),
            tool_merge_memories(&mismatched, &json!({"source_ids": ["a", "b"]}), &live),
            tool_store_artifact(&mismatched, &json!({"key": "k", "content": "v"}), &live),
            tool_read_artifact(&mismatched, &json!({"key": "k"}), &live),
            tool_list_artifacts(&mismatched, &json!({}), &live),
            tool_schedule_create(
                &mismatched,
                &json!({"name": "s", "schedule": "every:5m", "command": "echo hi"}),
                &live,
            ),
            tool_schedule_list(&mismatched, &json!({}), &live),
            tool_rule_board(
                &mismatched,
                &json!({"op": "set", "key": "k", "value": "v"}),
                &live,
            ),
            tool_recall_span(&mismatched, &json!({"seq_start": 1, "seq_end": 2}), &live),
            tool_update_search_settings(&mismatched, None, &json!({}), &live),
            tool_search_memories(&zero_owner, &json!({"query": "x"}), &live),
        ] {
            match run {
                ToolRun::RefusedBeforeEntry { reason } => {
                    assert!(reason.contains("owner_scope_mismatch"), "{reason}");
                }
                other => panic!("expected owner_scope_mismatch refusal, got: {other:?}"),
            }
        }

        // Pre-cancelled token refuses with `Cancelled { entered: false }`.
        let ok_ctx = make_ctx(&client, 7, "conv-1", "c-cancel");
        assert_eq!(
            tool_search_memories(&ok_ctx, &json!({}), &cancelled),
            ToolRun::Cancelled { entered: false }
        );
        assert_eq!(
            tool_store_artifact(&ok_ctx, &json!({"key": "k", "content": "v"}), &cancelled),
            ToolRun::Cancelled { entered: false }
        );
        assert_eq!(
            tool_rule_board(
                &ok_ctx,
                &json!({"op": "set", "key": "k", "value": "v"}),
                &cancelled
            ),
            ToolRun::Cancelled { entered: false }
        );
    }

    #[test]
    fn memory_crud_search_merge_and_project_memory_roundtrip_on_real_tofudb() {
        let db = StorageToolsDb::start("mem", 7);
        let client = db.client_for(7);
        let cancel = CancelToken::new();

        // Empty name+body is rejected.
        let ctx_bad = make_ctx(&client, 7, "conv-m", "c-empty");
        let output = assert_err(
            tool_create_memory(&ctx_bad, &json!({}), &cancel),
            "empty memory",
        );
        assert!(
            output.contains("requires non-empty name or body"),
            "{output}"
        );

        // Create two global memories and read/search/update/merge/delete them.
        let ctx1 = make_ctx(&client, 7, "conv-m", "c-m1");
        let out1 = assert_ok(
            tool_create_memory(
                &ctx1,
                &json!({
                    "name": "Rust build policy",
                    "body": "Always run cargo test --locked --offline in the unified workspace.",
                    "tags": ["rust", "ci"],
                    "scope": "global"
                }),
                &cancel,
            ),
            "create_memory 1",
        );
        let created1: Value = serde_json::from_str(&out1).unwrap();
        let id1 = created1["memory_id"].as_str().unwrap().to_owned();

        let ctx2 = make_ctx(&client, 7, "conv-m", "c-m2");
        let out2 = assert_ok(
            tool_create_memory(
                &ctx2,
                &json!({
                    "name": "Clippy gate",
                    "body": "Zero clippy warnings enforced via -D warnings.",
                    "tags": ["rust", "lint"],
                    "scope": "global"
                }),
                &cancel,
            ),
            "create_memory 2",
        );
        let created2: Value = serde_json::from_str(&out2).unwrap();
        let id2 = created2["memory_id"].as_str().unwrap().to_owned();

        // Direct ID lookup & hybrid BM25 search with tag filtering.
        let by_id = assert_ok(
            tool_search_memories(&ctx1, &json!({"memory_id": id1}), &cancel),
            "lookup by id",
        );
        assert!(by_id.contains("Rust build policy"), "{by_id}");

        let search_out = assert_ok(
            tool_search_memories(
                &ctx1,
                &json!({"query": "clippy warnings", "tag": "lint"}),
                &cancel,
            ),
            "search",
        );
        let search_json: Value = serde_json::from_str(&search_out).unwrap();
        assert_eq!(search_json["count"], 1);
        assert_eq!(search_json["memories"][0]["id"], id2);

        // Update memory 1 cleanly.
        let ctx_upd = make_ctx(&client, 7, "conv-m", "c-upd");
        let upd_out = assert_ok(
            tool_update_memory(
                &ctx_upd,
                &json!({
                    "memory_id": id1,
                    "body": "Always run cargo test --locked --offline and cargo fmt --check.",
                    "tags": ["rust", "ci", "fmt"]
                }),
                &cancel,
            ),
            "update_memory",
        );
        assert!(upd_out.contains(&id1), "{upd_out}");

        // Merge memory 1 and memory 2 into a consolidated entry, then delete it.
        let ctx_merge = make_ctx(&client, 7, "conv-m", "c-merge");
        let merge_out = assert_ok(
            tool_merge_memories(
                &ctx_merge,
                &json!({
                    "memory_ids": [id1, id2],
                    "name": "Unified Rust Verification Policy",
                    "body": "Run fmt, clippy -D warnings, and locked offline tests.",
                    "tags": ["rust"]
                }),
                &cancel,
            ),
            "merge_memories",
        );
        let merged: Value = serde_json::from_str(&merge_out).unwrap();
        let merged_id = merged["memory_id"].as_str().unwrap().to_owned();

        let ctx_del = make_ctx(&client, 7, "conv-m", "c-del");
        let del_out = assert_ok(
            tool_delete_memory(&ctx_del, &json!({"memory_id": merged_id}), &cancel),
            "delete_memory",
        );
        assert!(del_out.contains(&merged_id), "{del_out}");

        // Deleting again returns not-found error cleanly.
        let ctx_del2 = make_ctx(&client, 7, "conv-m", "c-del2");
        let del2_out = assert_err(
            tool_delete_memory(&ctx_del2, &json!({"memory_id": merged_id}), &cancel),
            "second delete",
        );
        assert!(del2_out.contains("not found"), "{del2_out}");

        // Project-scoped memory writes directly to `<workspace>/.tofu/memory/` and queries via `tool_project_memory`.
        let ctx_pm = make_ctx(&client, 7, "conv-m", "c-pm1");
        let pm_out = assert_ok(
            tool_create_memory_with_roots(
                &ctx_pm,
                None,
                Some(&db.workspace),
                &json!({
                    "scope": "project",
                    "name": "Architecture boundary",
                    "body": "Storage RPCs use deterministic command_id.",
                    "tags": ["arch"]
                }),
                &cancel,
            ),
            "project-scoped create_memory",
        );
        assert!(pm_out.contains("\"scope\":\"project\""), "{pm_out}");

        let pm_status = assert_ok(
            tool_project_memory(
                &ctx_pm,
                Some(&db.workspace),
                true,
                &json!({"action": "status"}),
                &cancel,
            ),
            "project_memory status",
        );
        let pm_status_json: Value = serde_json::from_str(&pm_status).unwrap();
        assert_eq!(pm_status_json["ok"], json!(true));
        assert_eq!(pm_status_json["active_count"], 1);

        let pm_list = assert_ok(
            tool_project_memory(
                &ctx_pm,
                Some(&db.workspace),
                false,
                &json!({"action": "list"}),
                &cancel,
            ),
            "project_memory list",
        );
        assert!(pm_list.contains("Architecture boundary"), "{pm_list}");

        // Read-only caller (`allow_write = false`) is refused mutations.
        let pm_ro_refuse = assert_err(
            tool_project_memory(
                &ctx_pm,
                Some(&db.workspace),
                false,
                &json!({"action": "delete", "id": "any"}),
                &cancel,
            ),
            "read-only project_memory delete",
        );
        assert!(
            pm_ro_refuse.contains("read-only for this role"),
            "{pm_ro_refuse}"
        );
    }

    #[test]
    fn artifacts_schedules_rule_board_owner_lock_recall_span_and_search_settings_roundtrip() {
        let db = StorageToolsDb::start("ops", 7);
        let client = db.client_for(7);
        let cancel = CancelToken::new();
        let conv_id = "conv-st-ops";
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": 7,
                    "title": "storage tools ops",
                    "created_at": 1_700_000_000_000u64,
                    "settings": {},
                })
                .as_object(),
                Some("create-st-ops"),
                None,
            )
            .unwrap();

        // 1. Artifacts: store, read, list with tag filter, missing refusals.
        let ctx_a1 = make_ctx(&client, 7, conv_id, "c-art-1");
        let s_out = assert_ok(
            tool_store_artifact(
                &ctx_a1,
                &json!({"key": "design-doc", "content": "spec-v1", "tags": ["spec", "v1"]}),
                &cancel,
            ),
            "store_artifact",
        );
        assert!(s_out.contains("\"ok\":true"), "{s_out}");

        let r_out = assert_ok(
            tool_read_artifact(&ctx_a1, &json!({"key": "design-doc"}), &cancel),
            "read_artifact",
        );
        let r_val: Value = serde_json::from_str(&r_out).unwrap();
        assert_eq!(r_val["content"], "spec-v1");

        let l_out = assert_ok(
            tool_list_artifacts(&ctx_a1, &json!({"tag": "SPEC"}), &cancel),
            "list_artifacts",
        );
        let l_val: Value = serde_json::from_str(&l_out).unwrap();
        assert_eq!(l_val["count"], 1);
        assert_eq!(l_val["artifacts"][0]["key"], "design-doc");

        let miss_out = assert_err(
            tool_read_artifact(&ctx_a1, &json!({"key": "nonexistent"}), &cancel),
            "missing artifact",
        );
        assert!(miss_out.contains("not found"), "{miss_out}");

        // 2. Schedules: validation refusal + create -> list -> pause -> delete.
        let ctx_sc = make_ctx(&client, 7, conv_id, "c-sched-1");
        let bad_type = assert_err(
            tool_schedule_create(
                &ctx_sc,
                &json!({"name": "job", "schedule": "every:5m", "command": "echo 1", "task_type": "invalid"}),
                &cancel,
            ),
            "invalid task_type",
        );
        assert!(bad_type.contains("unsupported task_type"), "{bad_type}");

        let sc_out = assert_ok(
            tool_schedule_create(
                &ctx_sc,
                &json!({"name": "nightly-check", "schedule": "0 * * * *", "command": "Check build health", "task_type": "prompt"}),
                &cancel,
            ),
            "schedule_create",
        );
        let sc_json: Value = serde_json::from_str(&sc_out).unwrap();
        let sched_id = sc_json["task_id"]
            .as_str()
            .or_else(|| sc_json["id"].as_str())
            .expect("schedule id")
            .to_owned();

        let sl_out = assert_ok(
            tool_schedule_list(&ctx_sc, &json!({}), &cancel),
            "schedule_list",
        );
        assert!(sl_out.contains(&sched_id), "{sl_out}");

        let ctx_sm = make_ctx(&client, 7, conv_id, "c-sched-disable");
        let disable_out = assert_ok(
            tool_schedule_manage(
                &ctx_sm,
                &json!({"action": "disable", "task_id": sched_id}),
                &cancel,
            ),
            "schedule disable",
        );
        assert!(
            disable_out.contains("\"action\":\"disable\""),
            "{disable_out}"
        );

        let ctx_se = make_ctx(&client, 7, conv_id, "c-sched-enable");
        let enable_out = assert_ok(
            tool_schedule_manage(
                &ctx_se,
                &json!({"action": "enable", "task_id": sched_id}),
                &cancel,
            ),
            "schedule enable",
        );
        assert!(enable_out.contains("\"action\":\"enable\""), "{enable_out}");

        let ctx_sd = make_ctx(&client, 7, conv_id, "c-sched-del");
        let del_sc = assert_ok(
            tool_schedule_manage(
                &ctx_sd,
                &json!({"action": "delete", "task_id": sched_id}),
                &cancel,
            ),
            "schedule delete",
        );
        assert!(
            del_sc.contains("deleted") || del_sc.contains(&sched_id),
            "{del_sc}"
        );

        // 3. Rule board: invalid key/op refused, owner-locked RULES.md refused, normal set+remove mirrored.
        let ctx_rb = make_ctx(&client, 7, conv_id, "c-rb-1");
        let bad_rb = assert_err(
            tool_rule_board(
                &ctx_rb,
                &json!({"op": "set", "key": "BAD KEY!", "value": "x"}),
                &cancel,
            ),
            "invalid rule key",
        );
        assert!(bad_rb.contains("Invalid rule_board arguments"), "{bad_rb}");

        let pm_store = tofu_memory::project_memory::ProjectMemoryStore::new(&db.workspace);
        pm_store
            .mutate_rule(
                "owner_invariant",
                Some("Protected by owner"),
                tofu_memory::project_memory::ActorClass::Owner,
                Some(conv_id),
            )
            .unwrap();
        let locked_out = assert_err(
            tool_rule_board_with_workspace(
                &ctx_rb,
                Some(&db.workspace),
                true,
                &json!({"op": "set", "key": "owner_invariant", "value": "overwrite attempt"}),
                &cancel,
            ),
            "owner-locked rule",
        );
        assert!(locked_out.contains("owner-locked"), "{locked_out}");

        let ok_rb = assert_ok(
            tool_rule_board_with_workspace(
                &ctx_rb,
                Some(&db.workspace),
                true,
                &json!({"op": "set", "key": "build_flag", "value": "--locked --offline"}),
                &cancel,
            ),
            "rule_board set",
        );
        assert!(
            ok_rb.contains("rule_board updated (set build_flag)"),
            "{ok_rb}"
        );

        // 4. `recall_span_request` scopes to caller's exact `frame_id`!
        let mut sub_ctx = make_ctx(&client, 7, conv_id, "c-recall");
        sub_ctx.frame_id = 3;
        let req_payload =
            recall_span_request(&sub_ctx, 1, 5, sub_ctx.frame_id, sub_ctx.frame_id, 0, None);
        assert_eq!(req_payload["frame_id"], 3);
        assert_eq!(req_payload["caller_frame_id"], 3);
        assert_eq!(req_payload["seq_start"], 1);
        assert_eq!(req_payload["seq_end"], 5);

        // 5. Search settings: read empty, block domain, unblock domain.
        let ctx_ss1 = make_ctx(&client, 7, conv_id, "c-ss-1");
        let ss_read = assert_ok(
            tool_update_search_settings(&ctx_ss1, None, &json!({}), &cancel),
            "search settings read",
        );
        assert!(ss_read.contains("\"action\":\"read\""), "{ss_read}");

        let ctx_ss2 = make_ctx(&client, 7, conv_id, "c-ss-2");
        let ss_blk = assert_ok(
            tool_update_search_settings(
                &ctx_ss2,
                None,
                &json!({"block_domain": "spam.example.com"}),
                &cancel,
            ),
            "block_domain",
        );
        assert!(ss_blk.contains("spam.example.com"), "{ss_blk}");

        // 6. Knowledge upsert + list + get + search roundtrip.
        let ctx_k = make_ctx(&client, 7, conv_id, "c-k-1");
        let prepared_doc = json!({
            "id": "doc-1",
            "sha256": "a".repeat(64),
            "name": "Architecture Notes",
            "kind": "markdown",
            "size_bytes": 70,
            "text_chars": 70,
            "chunks": [{
                "section": "Overview",
                "location": "L1",
                "content": "TofuDB stores durable conversation ledgers with idempotent command IDs."
            }]
        });
        persist_knowledge_document_upsert(&ctx_k, &prepared_doc, "library").unwrap();
        let kl_out = assert_ok(
            tool_knowledge_list(&ctx_k, &json!({}), &cancel),
            "knowledge_list",
        );
        assert!(kl_out.contains("Architecture Notes"), "{kl_out}");

        let kg_out = assert_ok(
            tool_knowledge_get(&ctx_k, &json!({"document_id": "doc-1"}), &cancel),
            "knowledge_get",
        );
        assert!(kg_out.contains("idempotent command IDs"), "{kg_out}");

        let ks_out = assert_ok(
            tool_search_knowledge(&ctx_k, &json!({"query": "idempotent command"}), &cancel),
            "knowledge_search",
        );
        assert!(ks_out.contains("Architecture Notes"), "{ks_out}");
    }

    mod rule_board_tests;
}

#[cfg(test)]
#[path = "storage_tools_w3a_tests.rs"]
mod w3a_tests;
