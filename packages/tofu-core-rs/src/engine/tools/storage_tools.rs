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
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::{StorageError, StorageV2Client};

use crate::engine::cancel::CancelToken;
use crate::engine::types::ToolRun;

/// Owner-scoped `record.*` namespace for durable agent memories.
pub const MEMORY_NAMESPACE: &str = "owner_memory_v1";
/// Owner-scoped `record.*` namespace for shared subagent artifacts.
pub const ARTIFACT_NAMESPACE: &str = "subagent_artifact_v1";

const ALLOWED_TASK_TYPES: [&str; 4] = ["command", "python", "prompt", "agent"];
const TOOL_UPDATABLE_SCHEDULE_FIELDS: [&str; 6] = [
    "name",
    "schedule",
    "command",
    "task_type",
    "description",
    "max_runtime",
];

/// Execution context passed to storage-backed built-in tools.
pub struct StorageToolContext<'a> {
    pub client: &'a Arc<StorageV2Client>,
    pub owner_user_id: u64,
    pub conversation_id: &'a str,
    pub task_id: &'a str,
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
        let hex: String = hasher.finalize()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("{tag}:{hex}")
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
    let hex: String = hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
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
        output: format!("Error ({action}): [{}] {}", err.code, err.message),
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

fn tokenize_lower(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|tok| tok.to_ascii_lowercase())
        .filter(|tok| !tok.is_empty())
        .collect()
}

// ── Memory tools (`record.*` in `owner_memory_v1`) ───────────────────────────

fn memory_record_matches_owner(val: &Value, owner_user_id: u64) -> bool {
    val.get("owner_user_id").and_then(Value::as_u64) == Some(owner_user_id)
}

fn score_memory_match(query_tokens: &[String], raw_query_lower: &str, record: &Value) -> f64 {
    let name = record.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = record
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = record.get("body").and_then(Value::as_str).unwrap_or("");
    let tags = extract_string_list(record.get("tags")).join(" ");

    if raw_query_lower.is_empty() {
        return 1.0;
    }
    let name_l = name.to_ascii_lowercase();
    let desc_l = desc.to_ascii_lowercase();
    let body_l = body.to_ascii_lowercase();
    let tags_l = tags.to_ascii_lowercase();

    let mut score = 0.0;
    if name_l.contains(raw_query_lower) {
        score += 5.0;
    }
    if tags_l.contains(raw_query_lower) {
        score += 4.0;
    }
    if desc_l.contains(raw_query_lower) {
        score += 3.0;
    }
    if body_l.contains(raw_query_lower) {
        score += 2.0;
    }
    for tok in query_tokens {
        if name_l.contains(tok.as_str()) {
            score += 2.5;
        }
        if tags_l.contains(tok.as_str()) {
            score += 2.0;
        }
        if desc_l.contains(tok.as_str()) {
            score += 1.5;
        }
        if body_l.contains(tok.as_str()) {
            score += 1.0;
        }
    }
    score
}

pub fn tool_search_memories(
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

    if let Some(memory_id) = args
        .get("memory_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let payload = json!({ "namespace": MEMORY_NAMESPACE, "key": memory_id });
        let row = match ctx
            .client
            .query("record.get", payload.as_object(), None, None)
        {
            Ok(v) => v,
            Err(err) => return storage_err_run("search_memories", err),
        };
        if row.is_null() {
            return ToolRun::Finished {
                output: format!("Memory {memory_id:?} not found."),
                is_error: false,
            };
        }
        let val = row.get("value").unwrap_or(&Value::Null);
        if !memory_record_matches_owner(val, ctx.owner_user_id) {
            return ToolRun::Finished {
                output: format!("Memory {memory_id:?} not found."),
                is_error: false,
            };
        }
        return ToolRun::Finished {
            output: json!({
                "memory": val,
                "version": row.get("version").and_then(Value::as_u64).unwrap_or(1),
            })
            .to_string(),
            is_error: false,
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

    let list_payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "include_value": true,
        "limit": 500,
    });
    let listed = match ctx
        .client
        .query("record.list", list_payload.as_object(), None, None)
    {
        Ok(v) => v,
        Err(err) => return storage_err_run("search_memories", err),
    };
    let rows = listed
        .as_array()
        .or_else(|| listed.get("items").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();

    let query_lower = query.to_ascii_lowercase();
    let query_tokens = tokenize_lower(query);

    let mut scored: Vec<(f64, Value)> = Vec::new();
    for row in rows {
        let val = row.get("value").cloned().unwrap_or(Value::Null);
        if !memory_record_matches_owner(&val, ctx.owner_user_id) {
            continue;
        }
        if val.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if let Some(want_scope) = scope_filter {
            if val.get("scope").and_then(Value::as_str) != Some(want_scope) {
                continue;
            }
        }
        if let Some(want_tag) = tag_filter {
            let tags = extract_string_list(val.get("tags"));
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(want_tag)) {
                continue;
            }
        }
        let score = score_memory_match(&query_tokens, &query_lower, &val);
        if score > 0.0 {
            let mut item = val;
            if let Some(obj) = item.as_object_mut() {
                obj.insert(
                    "version".into(),
                    json!(row.get("version").and_then(Value::as_u64).unwrap_or(1)),
                );
            }
            scored.push((score, item));
        }
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let ta =
                    a.1.get("updated_at_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                let tb =
                    b.1.get("updated_at_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                tb.cmp(&ta)
            })
    });
    let matches: Vec<Value> = scored.into_iter().take(top_k).map(|(_, v)| v).collect();
    ToolRun::Finished {
        output: json!({
            "query": query,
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
    let now = now_unix_ms();

    let memory_id = args
        .get("memory_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let slug = slugify(&effective_name);
            let suffix = short_hash_id(
                "m",
                &format!(
                    "{}:{}:{}:{}",
                    ctx.owner_user_id, ctx.task_id, ctx.call_id, effective_name
                ),
            );
            format!("{slug}-{suffix}")
        });

    let record = json!({
        "id": memory_id,
        "owner_user_id": ctx.owner_user_id,
        "name": effective_name,
        "description": description,
        "body": body,
        "tags": tags,
        "scope": scope,
        "enabled": true,
        "created_at_ms": now,
        "updated_at_ms": now,
    });
    let payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": memory_id,
        "value": record,
        "expected_version": 0,
    });
    let cmd_id = ctx.cmd_id("tool-mem-create");
    match ctx
        .client
        .command("record.put", payload.as_object(), Some(&cmd_id), None)
    {
        Ok(res) => ToolRun::Finished {
            output: json!({
                "ok": true,
                "memory_id": memory_id,
                "version": res.get("version").and_then(Value::as_u64).unwrap_or(1),
                "memory": record,
            })
            .to_string(),
            is_error: false,
        },
        Err(err) => storage_err_run("create_memory", err),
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

    let get_payload = json!({ "namespace": MEMORY_NAMESPACE, "key": memory_id });
    let row = match ctx
        .client
        .query("record.get", get_payload.as_object(), None, None)
    {
        Ok(v) => v,
        Err(err) => return storage_err_run("update_memory", err),
    };
    if row.is_null() {
        return ToolRun::Finished {
            output: format!("Error: memory {memory_id:?} not found"),
            is_error: true,
        };
    }
    let version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
    let mut record = row.get("value").cloned().unwrap_or(Value::Null);
    if !memory_record_matches_owner(&record, ctx.owner_user_id) {
        return ToolRun::Finished {
            output: format!("Error: memory {memory_id:?} not found"),
            is_error: true,
        };
    }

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
    obj.insert("updated_at_ms".into(), json!(now_unix_ms()));

    let put_payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": memory_id,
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

    let get_payload = json!({ "namespace": MEMORY_NAMESPACE, "key": memory_id });
    let row = match ctx
        .client
        .query("record.get", get_payload.as_object(), None, None)
    {
        Ok(v) => v,
        Err(err) => return storage_err_run("delete_memory", err),
    };
    if row.is_null() {
        return ToolRun::Finished {
            output: format!("Error: memory {memory_id:?} not found"),
            is_error: true,
        };
    }
    let val = row.get("value").unwrap_or(&Value::Null);
    if !memory_record_matches_owner(val, ctx.owner_user_id) {
        return ToolRun::Finished {
            output: format!("Error: memory {memory_id:?} not found"),
            is_error: true,
        };
    }
    let version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
    let del_payload = json!({
        "namespace": MEMORY_NAMESPACE,
        "key": memory_id,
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
    let mut verified_sources: Vec<(String, u64)> = Vec::new();
    let mut seen = HashSet::new();
    for mid in &source_ids {
        if !seen.insert(mid.clone()) {
            continue;
        }
        let get_payload = json!({ "namespace": MEMORY_NAMESPACE, "key": mid });
        let row = match ctx
            .client
            .query("record.get", get_payload.as_object(), None, None)
        {
            Ok(v) => v,
            Err(err) => return storage_err_run("merge_memories", err),
        };
        if row.is_null()
            || !memory_record_matches_owner(
                row.get("value").unwrap_or(&Value::Null),
                ctx.owner_user_id,
            )
        {
            return ToolRun::Finished {
                output: format!("Error: source memory {mid:?} not found"),
                is_error: true,
            };
        }
        verified_sources.push((
            mid.clone(),
            row.get("version").and_then(Value::as_u64).unwrap_or(0),
        ));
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
    for (idx, (src_id, ver)) in verified_sources.into_iter().enumerate() {
        if src_id == merged_id {
            continue;
        }
        let del_payload = json!({
            "namespace": MEMORY_NAMESPACE,
            "key": src_id,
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

    let action = parsed["action"].as_str().expect("validated timer action");
    let timer_id = parsed["timer_id"].as_str().expect("validated timer ID");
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
        _ => unreachable!("validated timer action"),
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
        _ => unreachable!("validated timer action"),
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
    let tools_config = args
        .get("tools_config")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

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
    let now_iso = now_utc_iso();

    let payload = json!({
        "user_id": ctx.owner_user_id,
        "task_id": sched_task_id,
        "name": name,
        "schedule": schedule,
        "command": command,
        "task_type": task_type,
        "description": description,
        "max_runtime": max_runtime,
        "max_executions": max_executions,
        "target_conv_id": target_conv_id,
        "expires_at": expires_at,
        "condition_command": condition_command,
        "condition_regex": condition_regex,
        "tools_config": tools_config,
        "enabled": 1,
        "created_at": now_iso,
        "updated_at": now_iso,
    });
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
                return ToolRun::Finished {
                    output: format!("Error: schedule_manage {action:?} requires task_id"),
                    is_error: true,
                };
            }
            let enabled = if action == "enable" { 1 } else { 0 };
            let payload = json!({
                "user_id": ctx.owner_user_id,
                "task_id": target_id,
                "enabled": enabled,
                "updated_at": now_utc_iso(),
            });
            let cmd_id = ctx.cmd_id(&format!("tool-sched-{action}"));
            match ctx.client.command(
                "scheduler.task.update",
                payload.as_object(),
                Some(&cmd_id),
                None,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": action,
                        "task_id": target_id,
                        "result": res,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.toggle", err),
            }
        }
        "update" => {
            if target_id.is_empty() {
                return ToolRun::Finished {
                    output: "Error: schedule_manage 'update' requires task_id".into(),
                    is_error: true,
                };
            }
            let Some(updates) = args.get("updates").and_then(Value::as_object) else {
                return ToolRun::Finished {
                    output: "Error: schedule_manage 'update' requires updates object".into(),
                    is_error: true,
                };
            };
            let mut payload = Map::new();
            payload.insert("user_id".into(), json!(ctx.owner_user_id));
            payload.insert("task_id".into(), json!(target_id));
            payload.insert("updated_at".into(), json!(now_utc_iso()));
            let mut applied = 0usize;
            for (k, v) in updates {
                if !TOOL_UPDATABLE_SCHEDULE_FIELDS.contains(&k.as_str()) {
                    continue;
                }
                if k == "task_type"
                    && v.as_str()
                        .is_none_or(|t| !ALLOWED_TASK_TYPES.contains(&t))
                {
                    return ToolRun::Finished {
                        output: format!("Error: unsupported task_type update {v}"),
                        is_error: true,
                    };
                }
                payload.insert(k.clone(), v.clone());
                applied += 1;
            }
            if applied == 0 {
                return ToolRun::Finished {
                    output: format!(
                        "Error: no updatable fields supplied (allowed: {:?})",
                        TOOL_UPDATABLE_SCHEDULE_FIELDS
                    ),
                    is_error: true,
                };
            }
            let cmd_id = ctx.cmd_id("tool-sched-update");
            match ctx
                .client
                .command("scheduler.task.update", Some(&payload), Some(&cmd_id), None)
            {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "update",
                        "task_id": target_id,
                        "result": res,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("schedule_manage.update", err),
            }
        }
        "delete" => {
            if target_id.is_empty() {
                return ToolRun::Finished {
                    output: "Error: schedule_manage 'delete' requires task_id".into(),
                    is_error: true,
                };
            }
            let payload = json!({"user_id": ctx.owner_user_id, "task_id": target_id});
            let cmd_id = ctx.cmd_id("tool-sched-delete");
            match ctx.client.command(
                "scheduler.task.delete",
                payload.as_object(),
                Some(&cmd_id),
                None,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": "delete",
                        "task_id": target_id,
                        "result": res,
                    })
                    .to_string(),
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
    if ctx.client.backend() != tofu_storage_client::StorageBackend::TofuDb {
        return None;
    }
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

pub fn tool_manage_agents(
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

    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("list");
    let swarm_key = default_swarm_key(ctx, args);
    let now = now_unix_ms();

    match action {
        "list" | "status" => tool_get_agent_result(ctx, args, cancel),
        "terminate" | "stop" => {
            let payload = json!({ "swarm_key": swarm_key, "now_ms": now });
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
                        "swarm_key": swarm_key,
                        "result": res,
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => storage_err_run("manage_agents.terminate", err),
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
            let state_payload = json!({ "swarm_key": swarm_key, "agent_id": agent_id });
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
                "swarm_key": swarm_key,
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
                            "swarm_key": swarm_key,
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
                "Error: unsupported manage_agents action {other:?} (supported: list, status, update, complete, terminate)"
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

pub fn tool_rule_board(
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
        let mut end = value.len().min(256);
        while end > 0 && !value.is_char_boundary(end) {
            end -= 1;
        }
        Some(value[..end].to_owned())
    } else {
        None
    };

    let (command_id, payload) = rule_board_request(ctx, op, key, value);
    match ctx.client.command(
        "turn.rule_board.mutate",
        payload.as_object(),
        Some(&command_id),
        None,
    ) {
        Ok(reply) => ToolRun::Finished {
            output: format!("rule_board updated ({op} {key}): {reply}"),
            is_error: false,
        },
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
