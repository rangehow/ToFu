//! Flat memory list, get, create, update, delete, toggle, merge, preview-clear, and clear handlers.

use super::*;
use crate::routes::sorted_json_sha256_hex;

const OWNER_MEMORY_NAMESPACE: &str = "owner_memory_v1";
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;
const RECORD_LIST_PROTOCOL_MAX_PAGE: usize = 1000;
const MEMORY_TEMPORAL_HALF_LIFE_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const MEMORY_TEMPORAL_BOOST_WEIGHT: f64 = 0.25;
const MEMORY_GRADUATION_RECURRENCE_THRESHOLD: u64 = 3;

#[inline]
fn owner_memory_storage_prefix(owner_id: i64) -> String {
    format!("{owner_id}:")
}

#[inline]
fn owner_memory_storage_key(owner_id: i64, memory_id: &str) -> String {
    format!("{owner_id}:{memory_id}")
}

#[derive(Clone, Debug)]
struct FrontEmbeddingConfig {
    base_url: String,
    model: String,
    api_key: Option<String>,
}

fn load_front_embedding_config(data_dir: &Path) -> Option<FrontEmbeddingConfig> {
    let candidates = [
        data_dir.join("config").join("server_config.json"),
        data_dir.join("server_config.json"),
    ];
    for path in &candidates {
        let Ok(raw) = crate::routes::database_panel::read_regular_nofollow_to_string_bounded(
            path,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) else {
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
            return Some(FrontEmbeddingConfig {
                base_url: base_url.trim_end_matches('/').to_owned(),
                model: model.to_owned(),
                api_key,
            });
        }
    }
    None
}

/// Fetches an optional dense embedding via the shared async `http_client::request_bytes`
/// (`docs/NETWORK.md`). Fails open to `None` immediately when unconfigured or unreachable.
pub(crate) async fn fetch_front_embedding_if_configured(
    data_dir: &Path,
    text: &str,
) -> Option<Vec<f32>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cfg = load_front_embedding_config(data_dir)?;
    let full_url = if cfg.base_url.ends_with("/embeddings") {
        cfg.base_url.clone()
    } else {
        format!("{}/embeddings", cfg.base_url.trim_end_matches('/'))
    };
    let clipped: String = trimmed.chars().take(8_000).collect();
    let payload = json!({
        "model": cfg.model,
        "input": clipped,
    })
    .to_string()
    .into_bytes();
    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    if let Some(ref key) = cfg.api_key {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    let resp = crate::routes::http_client::request_bytes(
        "POST",
        &full_url,
        &headers,
        Some(payload),
        3,
        false,
        4 * 1024 * 1024,
    )
    .await
    .ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&resp.body).ok()?;
    let arr = parsed
        .get("data")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|first| first.get("embedding"))
        .or_else(|| parsed.get("embedding"))
        .and_then(Value::as_array)?;
    if arr.is_empty() || arr.len() > 8192 {
        return None;
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let v = item.as_f64()? as f32;
        if !v.is_finite() {
            return None;
        }
        out.push(v);
    }
    Some(out)
}

fn normalize_storage_memory_for_api(
    owner_id: i64,
    row: &Value,
    scope_filter: &str,
    summary: bool,
) -> Option<Value> {
    let val = row.get("value").unwrap_or(row);
    let rec_owner = val.get("owner_user_id").and_then(Value::as_u64)?;
    if i64::try_from(rec_owner).ok() != Some(owner_id) {
        return None;
    }
    let rec_scope = val.get("scope").and_then(Value::as_str).unwrap_or("global");
    if scope_filter != "all" && rec_scope != scope_filter {
        return None;
    }
    let raw_key = row.get("key").and_then(Value::as_str).unwrap_or("");
    let prefix = owner_memory_storage_prefix(owner_id);
    let stripped_key = raw_key
        .strip_prefix(&prefix)
        .filter(|s| !s.is_empty())
        .unwrap_or(raw_key);
    let id = val
        .get("id")
        .and_then(Value::as_str)
        .or(if stripped_key.is_empty() {
            None
        } else {
            Some(stripped_key)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let mut obj = Map::new();
    obj.insert("id".to_owned(), Value::String(id.to_owned()));
    obj.insert(
        "name".to_owned(),
        Value::String(
            val.get("name")
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned(),
        ),
    );
    obj.insert(
        "description".to_owned(),
        Value::String(
            val.get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        ),
    );
    obj.insert(
        "tags".to_owned(),
        val.get("tags").cloned().unwrap_or_else(|| json!([])),
    );
    obj.insert("scope".to_owned(), Value::String(rec_scope.to_owned()));
    obj.insert(
        "enabled".to_owned(),
        Value::Bool(val.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
    );
    obj.insert(
        "status".to_owned(),
        Value::String(
            val.get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                .to_owned(),
        ),
    );
    if !summary {
        obj.insert(
            "body".to_owned(),
            Value::String(
                val.get("body")
                    .or_else(|| val.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
        );
    }
    for extra in [
        "recurrence_count",
        "graduation_proposal",
        "promoted_to",
        "promoted_at_ms",
        "valid_from_ms",
        "invalidated_at_ms",
        "superseded_by",
        "created_at_ms",
        "updated_at_ms",
    ] {
        if let Some(v) = val.get(extra) {
            obj.insert(extra.to_owned(), v.clone());
        }
    }
    if let Some(ver) = row.get("version").and_then(Value::as_u64) {
        obj.insert("version".to_owned(), json!(ver));
    }
    obj.insert("storage_backed".to_owned(), Value::Bool(true));
    Some(Value::Object(obj))
}

async fn fetch_storage_owner_memories(
    routes: &NativeRoutes,
    owner_id: i64,
    scope_filter: &str,
    summary: bool,
) -> Vec<Value> {
    let prefix = owner_memory_storage_prefix(owner_id);
    let mut after_key: Option<String> = None;
    let mut results = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    // Paginate strictly under the owner prefix (`"{owner_id}:"`) so shared SQL tables
    // never perform an unprefixed cross-owner full table scan.
    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(OWNER_MEMORY_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("include_value".to_owned(), Value::Bool(true));
        payload.insert("limit".to_owned(), json!(RECORD_LIST_PROTOCOL_MAX_PAGE));
        if let Some(ref cursor) = after_key {
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
        }
        let Ok(raw) = routes.query("record.list", payload).await else {
            break;
        };
        let rows = raw
            .as_array()
            .or_else(|| raw.get("items").and_then(Value::as_array))
            .or_else(|| raw.get("records").and_then(Value::as_array))
            .cloned()
            .unwrap_or_default();
        let page_len = rows.len();
        let mut last_key: Option<String> = None;
        for row in &rows {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                last_key = Some(k.to_owned());
            }
            if let Some(mem) =
                normalize_storage_memory_for_api(owner_id, row, scope_filter, summary)
            {
                let id = mem
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if id.is_empty() || seen_ids.insert(id) {
                    results.push(mem);
                }
            }
        }
        if page_len < RECORD_LIST_PROTOCOL_MAX_PAGE {
            break;
        }
        let Some(next) = last_key else {
            break;
        };
        if after_key.as_deref() == Some(next.as_str()) {
            break;
        }
        after_key = Some(next);
    }
    results
}

async fn fetch_storage_owner_memory_by_id(
    routes: &NativeRoutes,
    owner_id: i64,
    memory_id: &str,
) -> Option<(u64, Value)> {
    let prefixed_key = owner_memory_storage_key(owner_id, memory_id);
    for candidate_key in [prefixed_key.as_str(), memory_id] {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(OWNER_MEMORY_NAMESPACE.to_owned()),
        );
        payload.insert("key".to_owned(), Value::String(candidate_key.to_owned()));
        if let Ok(row) = routes.query("record.get", payload).await {
            if !row.is_null() {
                let version = row.get("version").and_then(Value::as_u64).unwrap_or(1);
                if let Some(normalized) =
                    normalize_storage_memory_for_api(owner_id, &row, "all", false)
                {
                    return Some((version, normalized));
                }
            }
        }
    }
    None
}

fn flat_memory_sync_command_id(
    owner_u64: u64,
    id: &str,
    now_ms: u64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_u64));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!("front-mem-sync:{owner_u64}:{id}:{now_ms}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("front-mem-sync:{owner_u64}:{now_ms}:{digest}")
    };
    (payload_out, cmd_id)
}

async fn mirror_memory_to_storage(routes: &NativeRoutes, owner_id: i64, record: &Value) {
    let Ok(owner_u64) = u64::try_from(owner_id) else {
        return;
    };
    let Some(id) = record
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let storage_key = owner_memory_storage_key(owner_id, id);
    let mut existing_version = 0u64;
    let mut existing_val = Map::new();
    let mut get_p = Map::new();
    get_p.insert(
        "namespace".to_owned(),
        Value::String(OWNER_MEMORY_NAMESPACE.to_owned()),
    );
    get_p.insert("key".to_owned(), Value::String(storage_key.clone()));
    if let Ok(row) = routes.query("record.get", get_p).await {
        if !row.is_null() {
            existing_version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
            if let Some(obj) = row.get("value").and_then(Value::as_object) {
                existing_val = obj.clone();
            }
        }
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000);
    if let Some(obj) = record.as_object() {
        for (k, v) in obj {
            existing_val.insert(k.clone(), v.clone());
        }
    }
    existing_val.insert("id".to_owned(), Value::String(id.to_owned()));
    existing_val.insert("owner_user_id".to_owned(), json!(owner_u64));
    existing_val
        .entry("status".to_owned())
        .or_insert_with(|| Value::String("active".to_owned()));
    existing_val
        .entry("recurrence_count".to_owned())
        .or_insert_with(|| json!(1));
    existing_val
        .entry("valid_from_ms".to_owned())
        .or_insert_with(|| json!(now_ms));
    existing_val
        .entry("created_at_ms".to_owned())
        .or_insert_with(|| json!(now_ms));
    existing_val.insert("updated_at_ms".to_owned(), json!(now_ms));

    let mut put_p = Map::new();
    put_p.insert(
        "namespace".to_owned(),
        Value::String(OWNER_MEMORY_NAMESPACE.to_owned()),
    );
    put_p.insert("key".to_owned(), Value::String(storage_key));
    put_p.insert("value".to_owned(), Value::Object(existing_val));
    if existing_version > 0 {
        put_p.insert("expected_version".to_owned(), json!(existing_version));
    }
    let (put_p, cmd_id) = flat_memory_sync_command_id(owner_u64, id, now_ms, put_p);
    let _ = routes.command("record.put", put_p, Some(cmd_id)).await;
}

fn flat_memory_delete_command_id(
    owner_id: i64,
    memory_id: &str,
    idx: usize,
    now_ms: u64,
) -> String {
    let idx_str = idx.to_string();
    let now_ms_str = now_ms.to_string();
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "front-mem-del",
        owner_id,
        format!("front-mem-del:{owner_id}:{memory_id}:{idx}:{now_ms}"),
        &[memory_id, idx_str.as_str(), now_ms_str.as_str()],
    )
}

async fn mirror_memory_delete_from_storage(routes: &NativeRoutes, owner_id: i64, memory_id: &str) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000);
    let prefixed_key = owner_memory_storage_key(owner_id, memory_id);
    for (idx, candidate_key) in [prefixed_key.as_str(), memory_id].into_iter().enumerate() {
        let mut del_p = Map::new();
        del_p.insert(
            "namespace".to_owned(),
            Value::String(OWNER_MEMORY_NAMESPACE.to_owned()),
        );
        del_p.insert("key".to_owned(), Value::String(candidate_key.to_owned()));
        let cmd_id = flat_memory_delete_command_id(owner_id, memory_id, idx, now_ms);
        let _ = routes.command("record.delete", del_p, Some(cmd_id)).await;
    }
}

pub(super) async fn handle_list_memories(
    routes: &NativeRoutes,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, "/api/v4/memory", request_id));
    };
    let scope = query_param(query, "scope").unwrap_or_else(|| "all".to_owned());
    let summary = query_param(query, "summary")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let data_dir = routes.data_dir();
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    let scope_for_disk = scope.clone();
    let Some(mut memories) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
        scan_flat_memories(&data_dir, &project_path, &scope_for_disk, summary, false)
    })
    .await
    .ok()
    .flatten() else {
        return Some(v4_internal_error(
            method,
            "Failed to list memories",
            "/api/v4/memory",
            request_id,
        ));
    };

    // Unify with `owner_memory_v1` in TofuDB so agent-created memories are
    // immediately visible and deduplicated alongside flat `.md` memories.
    let storage_memories = fetch_storage_owner_memories(routes, owner_id, &scope, summary).await;
    if !storage_memories.is_empty() {
        let mut by_id_idx: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (idx, mem) in memories.iter().enumerate() {
            if let Some(id) = mem.get("id").and_then(Value::as_str) {
                by_id_idx.insert(id.to_owned(), idx);
            }
        }
        for sm in storage_memories {
            let Some(id) = sm.get("id").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            if let Some(&idx) = by_id_idx.get(&id) {
                if let (Some(dst), Some(src)) = (memories[idx].as_object_mut(), sm.as_object()) {
                    for extra in [
                        "recurrence_count",
                        "graduation_proposal",
                        "promoted_to",
                        "promoted_at_ms",
                        "valid_from_ms",
                        "invalidated_at_ms",
                        "superseded_by",
                    ] {
                        if let Some(v) = src.get(extra) {
                            dst.entry(extra.to_owned()).or_insert_with(|| v.clone());
                        }
                    }
                }
            } else {
                by_id_idx.insert(id, memories.len());
                memories.push(sm);
            }
        }
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"memories": memories}),
        request_id,
    ))
}

pub(super) async fn handle_get_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    memory_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !validate_memory_id(memory_id) {
        return Some(v4_not_found(method, "Memory not found", path, request_id));
    }
    let data_dir = routes.data_dir();
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    let id_owned = memory_id.to_owned();

    enum ProbeOutcome {
        Found(Value),
        NotFound,
        Fallback,
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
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
    else {
        return Some(v4_internal_error(
            method,
            "Failed to read memory",
            path,
            request_id,
        ));
    };

    match outcome {
        ProbeOutcome::Found(mem) => Some(v4_conditional_read_response(
            method, headers, &mem, request_id,
        )),
        ProbeOutcome::NotFound => {
            if let Some((_, storage_mem)) =
                fetch_storage_owner_memory_by_id(routes, owner_id, memory_id).await
            {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &storage_mem,
                    request_id,
                ));
            }
            Some(v4_not_found(method, "Memory not found", path, request_id))
        }
        ProbeOutcome::Fallback => Some(v4_not_found(method, "Memory not found", path, request_id)),
    }
}

pub(super) async fn handle_preview_clear_memories(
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
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    let Some(memories) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
        scan_flat_memories(&data_dir, &project_path, "all", true, false)
    })
    .await
    .ok()
    .flatten() else {
        return Some(v4_internal_error(
            method,
            "Failed to preview clear memories",
            path,
            request_id,
        ));
    };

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

pub(super) fn make_memory_id(name: &str) -> String {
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

pub(super) fn allocate_memory_id(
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

pub(super) fn persist_new_memory_file(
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

pub(super) async fn handle_create_memory(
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
    let (Some(owner_id), Some(ctx)) = (require_owner_id(principal), principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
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
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    enum WriteOutcome {
        Created(Value),
        IoError(String),
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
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
    else {
        return Some(v4_internal_error(
            method,
            "Failed to create memory",
            path,
            request_id,
        ));
    };

    match outcome {
        WriteOutcome::Created(val) => {
            mirror_memory_to_storage(routes, owner_id, &val).await;
            Some(v4_json_response(
                method,
                StatusCode::CREATED,
                &val,
                request_id,
            ))
        }
        WriteOutcome::IoError(msg) => Some(v4_internal_error(method, &msg, path, request_id)),
    }
}

pub(super) async fn handle_update_memory(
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
    let (Some(owner_id), Some(ctx)) = (require_owner_id(principal), principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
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
    let explicit_project_path = parsed
        .get("project_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();

    enum UpdateOutcome {
        Updated(Value),
        NotFound,
        BadRequest(String),
        Fallback,
        RevisionConflict,
        IoError(String),
    }

    let updates_for_storage = updates.clone();
    let id_for_storage = id_clean.clone();
    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = explicit_project_path
            .unwrap_or_else(|| resolve_project_path_from(raw_project_path, project_root));
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        let (filepath, scope, mut target, retained_frontmatter, revision) =
            match locate_flat_memory(&data_dir, &project_path, &id_clean) {
                LocatedMemory::Flat(flat) => (
                    flat.filepath,
                    flat.scope,
                    flat.record,
                    flat.retained_frontmatter,
                    flat.revision,
                ),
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
    else {
        return Some(v4_internal_error(
            method,
            "Failed to update memory",
            path,
            request_id,
        ));
    };

    match outcome {
        UpdateOutcome::Updated(val) => {
            mirror_memory_to_storage(routes, owner_id, &val).await;
            Some(v4_json_response(method, StatusCode::OK, &val, request_id))
        }
        UpdateOutcome::NotFound => {
            if let Some((_, mut storage_mem)) =
                fetch_storage_owner_memory_by_id(routes, owner_id, &id_for_storage).await
            {
                if let Some(obj) = storage_mem.as_object_mut() {
                    for key in UPDATABLE_KEYS {
                        if let Some(val) = updates_for_storage.get(key) {
                            obj.insert(key.to_owned(), val.clone());
                        }
                    }
                }
                mirror_memory_to_storage(routes, owner_id, &storage_mem).await;
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &storage_mem,
                    request_id,
                ));
            }
            Some(v4_not_found(method, "Memory not found", path, request_id))
        }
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

pub(super) async fn handle_delete_memory(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    memory_id: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let id_clean =
        match validate_memory_id_strict(&Value::String(memory_id.to_owned()), "memory_id") {
            Ok(id) => id,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        };
    let id_for_storage = id_clean.clone();
    let data_dir = routes.data_dir();
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();

    enum DeleteOutcome {
        Deleted,
        NotFound,
        BadRequest(String),
        Fallback,
        RevisionConflict,
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        match locate_flat_memory(&data_dir, &project_path, &id_clean) {
            LocatedMemory::Flat(flat) => {
                let LocatedFlatMemory {
                    filepath,
                    scope,
                    revision,
                    ..
                } = *flat;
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
    else {
        return Some(v4_internal_error(
            method,
            "Failed to delete memory",
            path,
            request_id,
        ));
    };

    match outcome {
        DeleteOutcome::Deleted => {
            mirror_memory_delete_from_storage(routes, owner_id, &id_for_storage).await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"deleted": true}),
                request_id,
            ))
        }
        DeleteOutcome::NotFound => {
            if fetch_storage_owner_memory_by_id(routes, owner_id, &id_for_storage)
                .await
                .is_some()
            {
                mirror_memory_delete_from_storage(routes, owner_id, &id_for_storage).await;
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"deleted": true}),
                    request_id,
                ));
            }
            Some(v4_not_found(method, "Memory not found", path, request_id))
        }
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

pub(super) async fn handle_toggle_memory(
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
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    enum ToggleOutcome {
        Ok(Value),
        NotFound,
        // A package exists on disk but the visibility check rejected its
        // canonical path. Do not fall back to a same-id storage memory: that
        // fallback is how a project-path symlink escape used to succeed.
        PackageNotFound,
        PackageUnavailable,
        Fallback,
        RevisionConflict,
        IoError(String),
    }

    let id_for_storage = id_clean.clone();
    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
        let _guard = memory_fs_mutex().lock().unwrap_or_else(|p| p.into_inner());
        let owner_package =
            skills::owner_global_skills_dir(&data_dir, owner_user_id).join(&id_clean);
        let located = if owner_package.join("SKILL.md").is_file() {
            LocatedMemory::Package {
                directory: owner_package,
                scope: "global",
            }
        } else {
            locate_flat_memory(&data_dir, &project_path, &id_clean)
        };
        let (filepath, scope, mut target, retained_frontmatter, revision) = match located {
            LocatedMemory::Flat(flat) => (
                flat.filepath,
                flat.scope,
                flat.record,
                flat.retained_frontmatter,
                flat.revision,
            ),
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
                    Err(SkillToggleError::NotFound) => ToggleOutcome::PackageNotFound,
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
    else {
        return Some(v4_internal_error(
            method,
            "Failed to toggle memory",
            path,
            request_id,
        ));
    };

    match outcome {
        ToggleOutcome::Ok(val) => {
            mirror_memory_to_storage(routes, owner_user_id, &val).await;
            Some(v4_json_response(method, StatusCode::OK, &val, request_id))
        }
        ToggleOutcome::PackageNotFound => {
            Some(v4_not_found(method, "Memory not found", path, request_id))
        }
        ToggleOutcome::NotFound => {
            if let Some((_, mut storage_mem)) =
                fetch_storage_owner_memory_by_id(routes, owner_user_id, &id_for_storage).await
            {
                let cur_enabled = storage_mem
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let next_enabled = explicit_enabled.unwrap_or(!cur_enabled);
                if let Some(obj) = storage_mem.as_object_mut() {
                    obj.insert("enabled".to_owned(), Value::Bool(next_enabled));
                }
                mirror_memory_to_storage(routes, owner_user_id, &storage_mem).await;
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &storage_mem,
                    request_id,
                ));
            }
            Some(v4_not_found(method, "Memory not found", path, request_id))
        }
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

pub(super) async fn handle_merge_memories(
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
    let (Some(owner_id), Some(ctx)) = (require_owner_id(principal), principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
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
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();

    enum MergeOutcome {
        Merged(Value),
        BadRequest(String),
        SourceUnavailable(String),
        PolicyConflict(String),
        IoError(String),
    }

    let Ok(outcome) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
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
                LocatedMemory::Flat(flat) => {
                    let LocatedFlatMemory {
                        filepath,
                        scope,
                        record,
                        mut retained_frontmatter,
                        revision,
                    } = *flat;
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
            if let FlatFileOutcome::Ok {
                record: Value::Object(projected),
                ..
            } = project_flat_memory_file(&md, &merged_path, &scope, false, false)
            {
                for key in [
                    "allow_implicit_invocation",
                    "requires_tools",
                    "requires_any_bins",
                    "requires_os",
                    "homepage",
                    "primary_env",
                    "install_specs",
                    "always",
                    "eligible",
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
    else {
        return Some(v4_internal_error(
            method,
            "Failed to merge memories",
            path,
            request_id,
        ));
    };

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

pub(super) async fn handle_clear_memories(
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
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    let Some(result) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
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
    .ok()
    .flatten() else {
        return Some(v4_internal_error(
            method,
            "Failed to clear memories",
            path,
            request_id,
        ));
    };

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

fn sanitize_slug_ascii(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if matches!(ch, '_' | '-' | ' ' | '.') && !prev_sep && !out.is_empty() {
            out.push('-');
            prev_sep = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    let trimmed = out.trim_matches(['-', '_', '.']).to_owned();
    if trimmed.is_empty() {
        format!("promoted-{}", &sha256_hex(raw.as_bytes())[..8])
    } else {
        trimmed
    }
}

/// `GET /api/v4/memory/search` — persistent BM25+HNSW+RRF+TemporalBoost hybrid
/// search over `owner_memory_v1` merged with cached flat `.md` experience memories.
pub(super) async fn handle_search_memories(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("agents:memory") {
        return Some(v4_forbidden(
            method,
            "Missing required scope: agents:memory",
            path,
            request_id,
        ));
    }
    let raw_q = query_param(query, "q")
        .or_else(|| query_param(query, "query"))
        .unwrap_or_default();
    let q = tofu_contracts::storage_protocol::normalize_hybrid_index_query(&raw_q).to_owned();
    let scope_raw = query_param(query, "scope").unwrap_or_else(|| "all".to_owned());
    let scope_filter = match scope_raw.trim() {
        "" | "all" => None,
        "global" => Some("global"),
        "project" => Some("project"),
        _ => {
            return Some(v4_bad_request(
                method,
                "scope must be 'all', 'global', or 'project'",
                path,
                request_id,
            ));
        }
    };
    let tag_filter = query_param(query, "tag")
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let limit = query_param(query, "limit")
        .or_else(|| query_param(query, "top_k"))
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, 100))
        .unwrap_or(20);

    if q.is_empty() {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "query": "",
                "mode": "empty",
                "count": 0,
                "memories": [],
                "hits": [],
            }),
            request_id,
        ));
    }

    let data_dir = routes.data_dir();
    let raw_project_path = query_param(query, "project_path");
    let project_root = routes.project_root();
    let now_ms = now_millis().max(0) as u64;

    let query_embedding = fetch_front_embedding_if_configured(&data_dir, &q).await;
    let fetch_limit = if tag_filter.is_some() {
        limit.saturating_mul(4).clamp(limit, 200)
    } else {
        limit
    };
    let mut rpc_payload = Map::new();
    rpc_payload.insert("user_id".to_owned(), json!(owner_id));
    rpc_payload.insert(
        "namespace".to_owned(),
        Value::String(OWNER_MEMORY_NAMESPACE.to_owned()),
    );
    rpc_payload.insert("query".to_owned(), Value::String(q.clone()));
    if let Some(ref emb) = query_embedding {
        rpc_payload.insert("embedding".to_owned(), json!(emb));
    }
    if let Some(scope) = scope_filter {
        rpc_payload.insert("scope".to_owned(), Value::String(scope.to_owned()));
    }
    rpc_payload.insert("limit".to_owned(), json!(fetch_limit));
    rpc_payload.insert("include_records".to_owned(), Value::Bool(true));
    rpc_payload.insert(
        "temporal_boost".to_owned(),
        json!({
            "reference_time_ms": now_ms,
            "half_life_ms": MEMORY_TEMPORAL_HALF_LIFE_MS,
            "weight": MEMORY_TEMPORAL_BOOST_WEIGHT,
        }),
    );

    let (mut mode, storage_hits) = match routes.query("hybrid_index.search", rpc_payload).await {
        Ok(val) => {
            let m = val
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("bm25")
                .to_owned();
            let hits = val
                .get("hits")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            (m, hits)
        }
        Err(err) if err.code == "database_unsupported" => ("bm25".to_owned(), Vec::new()),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };

    let mut ranked: Vec<(f64, Value)> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for hit in storage_hits {
        let Some(rec) = hit.get("record") else {
            continue;
        };
        let row_wrap = json!({
            "key": hit.get("key").cloned().unwrap_or(Value::Null),
            "value": rec,
            "version": hit.get("version").cloned().unwrap_or_else(|| json!(1)),
        });
        let Some(mut normalized) = normalize_storage_memory_for_api(
            owner_id,
            &row_wrap,
            scope_filter.unwrap_or("all"),
            false,
        ) else {
            continue;
        };
        if normalized.get("enabled").and_then(Value::as_bool) == Some(false)
            || normalized.get("status").and_then(Value::as_str) != Some("active")
        {
            continue;
        }
        if let Some(ref want_tag) = tag_filter {
            let has_tag = normalized
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|t| t.eq_ignore_ascii_case(want_tag))
                });
            if !has_tag {
                continue;
            }
        }
        let id = normalized
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !id.is_empty() && !seen_ids.insert(id) {
            continue;
        }
        let score = hit.get("score").and_then(Value::as_f64).unwrap_or(0.0);
        if let Some(obj) = normalized.as_object_mut() {
            obj.insert("score".to_owned(), json!(score));
            if let Some(v) = hit.get("bm25_score").filter(|v| !v.is_null()) {
                obj.insert("bm25_score".to_owned(), v.clone());
            }
            if let Some(v) = hit.get("vector_score").filter(|v| !v.is_null()) {
                obj.insert("vector_score".to_owned(), v.clone());
            }
            if let Some(v) = hit.get("matched_terms") {
                obj.insert("matched_terms".to_owned(), v.clone());
            }
        }
        ranked.push((score, normalized));
    }

    // Merge unmirrored flat disk `.md` memories (cached via exact stat stamps).
    let scope_for_disk = scope_filter.unwrap_or("all").to_owned();
    let q_for_disk = q.clone();
    let tag_for_disk = tag_filter.clone();
    if let Ok(Some(flat_rows)) = crate::spawn_blocking(move || {
        let project_path = resolve_project_path_from(raw_project_path, project_root);
        scan_flat_memories(&data_dir, &project_path, &scope_for_disk, false, false)
    })
    .await
    {
        let mut eligible: Vec<Value> = Vec::new();
        let mut texts: Vec<String> = Vec::new();
        for mem in flat_rows {
            let id = mem.get("id").and_then(Value::as_str).unwrap_or("");
            if !id.is_empty() && seen_ids.contains(id) {
                continue;
            }
            if mem.get("enabled").and_then(Value::as_bool) == Some(false)
                || mem
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("active")
                    != "active"
            {
                continue;
            }
            if let Some(ref want_tag) = tag_for_disk {
                let has_tag = mem
                    .get("tags")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|t| t.eq_ignore_ascii_case(want_tag))
                    });
                if !has_tag {
                    continue;
                }
            }
            let name = mem.get("name").and_then(Value::as_str).unwrap_or("");
            let desc = mem.get("description").and_then(Value::as_str).unwrap_or("");
            let body = mem.get("body").and_then(Value::as_str).unwrap_or("");
            texts.push(format!("{name}\n{desc}\n{body}"));
            eligible.push(mem);
        }
        if !eligible.is_empty() {
            let q_tokens = crate::routes::agents::memory_tokenize(&q_for_disk);
            let bm25_hits = crate::routes::agents::bm25_rank(&q_tokens, &texts);
            for (idx, bm25_score) in bm25_hits.into_iter().take(limit) {
                if bm25_score <= 0.0 {
                    continue;
                }
                let mut mem = eligible[idx].clone();
                let id = mem
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !id.is_empty() && !seen_ids.insert(id) {
                    continue;
                }
                let rrf_like = 1.0 / (60.0 + (ranked.len() + 1) as f64);
                if let Some(obj) = mem.as_object_mut() {
                    obj.insert("score".to_owned(), json!(rrf_like));
                    obj.insert("bm25_score".to_owned(), json!(bm25_score));
                }
                ranked.push((rrf_like, mem));
            }
        }
    }

    if ranked.is_empty() && mode == "empty" {
        mode = "bm25".to_owned();
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    ranked.truncate(limit);
    let memories: Vec<Value> = ranked.into_iter().map(|(_, v)| v).collect();

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "query": q,
            "mode": mode,
            "count": memories.len(),
            "memories": memories,
            "hits": memories,
        }),
        request_id,
    ))
}

/// `POST /api/v4/memory/{memory_id}/promote` — one-click graduation of a 3× recurring
/// experience memory into a durable Skill (`SKILL.md`), My Context `work_rule`, or
/// repo-native `.tofu/memory/RULES.md` `project_rule`.
pub(super) async fn handle_promote_memory(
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
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("agents:memory") {
        return Some(v4_forbidden(
            method,
            "Missing required scope: agents:memory",
            path,
            request_id,
        ));
    }
    if !validate_memory_id(memory_id) {
        return Some(v4_not_found(method, "Memory not found", path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "target",
            "project_path",
            "force",
            "name",
            "condition",
            "action",
            "scope",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let target = match parsed.get("target").and_then(Value::as_str).map(str::trim) {
        Some(t @ ("skill" | "work_rule" | "project_rule")) => t.to_owned(),
        _ => {
            return Some(v4_bad_request(
                method,
                "target must be one of 'skill', 'work_rule', or 'project_rule'",
                path,
                request_id,
            ));
        }
    };
    let force = parsed
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let custom_name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let custom_condition = parsed
        .get("condition")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let custom_action = parsed
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let skill_scope = parsed
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| matches!(*s, "global" | "project"))
        .unwrap_or("global")
        .to_owned();
    let raw_project_path = parsed
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| query_param(query, "project_path"));

    // 1. Locate memory in storage (`owner_memory_v1`) first, then flat `.md` fallback.
    let mut memory_val = fetch_storage_owner_memory_by_id(routes, owner_id, memory_id)
        .await
        .map(|(_, v)| v);
    let data_dir = routes.data_dir();
    let project_root = routes.project_root();
    if memory_val.is_none() {
        let data_dir_c = data_dir.clone();
        let raw_proj_c = raw_project_path.clone();
        let proj_root_c = project_root.clone();
        let id_c = memory_id.to_owned();
        if let Ok(found) = crate::spawn_blocking(move || {
            let project_path = resolve_project_path_from(raw_proj_c, proj_root_c);
            let candidates = [
                (
                    data_dir_c
                        .join("memories")
                        .join("global")
                        .join(format!("{id_c}.md")),
                    "global",
                ),
                (
                    project_path
                        .join(".tofu")
                        .join("memories")
                        .join(format!("{id_c}.md")),
                    "project",
                ),
            ];
            for (filepath, scope) in candidates {
                if filepath.exists() {
                    if let FlatFileOutcome::Ok { record, .. } =
                        read_flat_memory_file(&filepath, scope, true, false)
                    {
                        return Some(record);
                    }
                }
            }
            None
        })
        .await
        {
            memory_val = found;
        }
    }
    let Some(mut mem) = memory_val else {
        return Some(v4_not_found(method, "Memory not found", path, request_id));
    };

    let recurrence_count = mem
        .get("recurrence_count")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if recurrence_count < MEMORY_GRADUATION_RECURRENCE_THRESHOLD && !force {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "recurrence_threshold_not_met",
            &format!(
                "Memory '{memory_id}' has recurrence_count={recurrence_count} (requires >= {MEMORY_GRADUATION_RECURRENCE_THRESHOLD}; pass force=true to promote anyway)"
            ),
            path,
            request_id,
        ));
    }

    let mem_name = custom_name
        .or_else(|| {
            mem.get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| memory_id.to_owned());
    let mem_desc = mem
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let mem_body = mem
        .get("body")
        .or_else(|| mem.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let effective_action = custom_action.unwrap_or_else(|| {
        if !mem_body.is_empty() {
            mem_body.clone()
        } else if !mem_desc.is_empty() {
            mem_desc.clone()
        } else {
            mem_name.clone()
        }
    });
    let effective_condition = custom_condition.unwrap_or_else(|| {
        if !mem_desc.is_empty() {
            format!("When working on {mem_name} ({mem_desc})")
        } else {
            format!("When working on {mem_name}")
        }
    });

    let target_c = target.clone();
    let id_c = memory_id.to_owned();
    let data_dir_c = data_dir.clone();
    let raw_proj_c = raw_project_path.clone();
    let proj_root_c = project_root.clone();
    let mem_name_c = mem_name.clone();
    let mem_desc_c = mem_desc.clone();
    let mem_body_c = if mem_body.is_empty() {
        effective_action.clone()
    } else {
        mem_body.clone()
    };

    let promoted_result: Result<Value, String> = match crate::spawn_blocking(move || {
        match target_c.as_str() {
            "skill" => {
                let skill_id = sanitize_slug_ascii(&mem_name_c, 64);
                let project_path = resolve_project_path_from(raw_proj_c, proj_root_c);
                let skill_dir = if skill_scope == "project" {
                    project_path.join(".tofu").join("skills").join(&skill_id)
                } else {
                    data_dir_c
                        .join("skills")
                        .join("users")
                        .join(owner_id.to_string())
                        .join(&skill_id)
                };
                let skill_file = skill_dir.join("SKILL.md");
                let desc_line = if mem_desc_c.is_empty() {
                    mem_name_c.clone()
                } else {
                    mem_desc_c.clone()
                };
                let yaml_name = serde_json::to_string(&mem_name_c).unwrap_or_else(|_| "\"skill\"".into());
                let yaml_desc = serde_json::to_string(&desc_line).unwrap_or_else(|_| "\"\"".into());
                let content = format!(
                    "---\nname: {yaml_name}\ndescription: {yaml_desc}\npromoted_from_memory: {id_c}\nrecurrence_count: {recurrence_count}\n---\n\n# {mem_name_c}\n\n{mem_body_c}\n"
                );
                write_text_file_atomic(&skill_file, &content, false)
                    .map_err(|e| format!("Failed to write SKILL.md: {e}"))?;
                Ok(json!({
                    "kind": "skill",
                    "id": skill_id,
                    "scope": skill_scope,
                    "path": skill_file.to_string_lossy(),
                }))
            }
            "work_rule" => {
                let item = crate::routes::user_context::add_promoted_work_rule(
                    &data_dir_c,
                    owner_id,
                    &effective_condition,
                    &effective_action,
                )?;
                Ok(json!({
                    "kind": "work_rule",
                    "item": item,
                }))
            }
            "project_rule" => {
                let project_path = resolve_project_path_from(raw_proj_c, proj_root_c);
                let rule_key = sanitize_slug_ascii(&mem_name_c, 60);
                let rule_value: String = effective_action.chars().take(1_000).collect();
                let store = tofu_memory::project_memory::ProjectMemoryStore::new(&project_path);
                let rules = store
                    .mutate_rule(
                        &rule_key,
                        Some(&rule_value),
                        tofu_memory::project_memory::ActorClass::Owner,
                        None,
                    )
                    .map_err(|e| format!("Failed to write project rule: {e}"))?;
                Ok(json!({
                    "kind": "project_rule",
                    "key": rule_key,
                    "value": rule_value,
                    "rules_count": rules.len(),
                    "project_path": project_path.to_string_lossy(),
                }))
            }
            _ => Err("Unsupported promotion target".to_owned()),
        }
    })
    .await
    {
        Ok(res) => res,
        Err(err) => Err(format!("Promotion worker failed: {err}")),
    };

    let artifact = match promoted_result {
        Ok(val) => val,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    let now_ms = now_millis().max(0) as u64;
    if let Some(obj) = mem.as_object_mut() {
        obj.insert(
            "promoted_to".to_owned(),
            json!({
                "target": target,
                "artifact": artifact,
                "promoted_at_ms": now_ms,
            }),
        );
        obj.insert("promoted_at_ms".to_owned(), json!(now_ms));
        obj.remove("graduation_proposal");
    }
    mirror_memory_to_storage(routes, owner_id, &mem).await;

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "promoted": true,
            "memory_id": memory_id,
            "target": target,
            "recurrence_count": recurrence_count,
            "artifact": artifact,
            "memory": mem,
        }),
        request_id,
    ))
}

#[cfg(test)]
mod search_query_tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::fmt::Write as _;
    use std::sync::{Arc, Mutex};
    use tofu_contracts::storage_protocol::HYBRID_INDEX_MAX_QUERY_CHARS;

    struct RecordingStore {
        calls: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl ApiStoragePort for RecordingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.calls
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            Ok(json!({ "mode": "bm25", "count": 0, "hits": [] }))
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "database_unsupported",
                "unused in test",
                false,
                None,
                None,
            ))
        }
    }

    fn percent_encode(input: &str) -> String {
        let mut out = String::with_capacity(input.len() * 3);
        for byte in input.as_bytes() {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    }

    #[tokio::test]
    async fn handle_search_memories_clamps_long_utf8_query_and_succeeds() {
        let store = Arc::new(RecordingStore {
            calls: Mutex::new(Vec::new()),
        });
        let data_dir = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(data_dir.path());
        let principal = AuthContext {
            key_id: "k1".to_owned(),
            name: "test".to_owned(),
            scopes: BTreeSet::from(["agents:memory".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "acct-7".to_owned(),
            tenant_id: Some("1".to_owned()),
        };
        let raw_query = format!("  {}🦀  ", "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS + 500));
        let qs = format!("q={}", percent_encode(&raw_query));
        let response = handle_search_memories(
            &routes,
            &Method::GET,
            "/api/v4/memory/search",
            Some(&qs),
            &HeaderMap::new(),
            Some(&principal),
            "req-long-query",
        )
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let calls = store.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "hybrid_index.search");
        let forwarded = calls[0].1["query"].as_str().unwrap();
        assert_eq!(forwarded.chars().count(), HYBRID_INDEX_MAX_QUERY_CHARS);
        assert_eq!(forwarded, "中".repeat(HYBRID_INDEX_MAX_QUERY_CHARS));
    }

    #[test]
    fn flat_memory_sync_command_id_is_content_addressed_and_bounded() {
        let mut p1 = Map::new();
        p1.insert("namespace".into(), json!(OWNER_MEMORY_NAMESPACE));
        p1.insert("key".into(), json!("7:mem-1"));
        p1.insert(
            "value".into(),
            json!({"id": "mem-1", "body": "first", "meta": {"b": 2, "a": 1}}),
        );

        let mut p2 = Map::new();
        p2.insert(
            "value".into(),
            json!({"meta": {"a": 1, "b": 2}, "body": "first", "id": "mem-1"}),
        );
        p2.insert("key".into(), json!("7:mem-1"));
        p2.insert("namespace".into(), json!(OWNER_MEMORY_NAMESPACE));

        let ts = 1_765_967_755_118u64;
        let (ret1, id1) = flat_memory_sync_command_id(7, "mem-1", ts, p1.clone());
        let (_, id2) = flat_memory_sync_command_id(7, "mem-1", ts, p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix("front-mem-sync:7:mem-1:1765967755118:")
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        let mut p_changed = p1.clone();
        p_changed.insert("value".into(), json!({"id": "mem-1", "body": "second"}));
        let (_, id_changed) = flat_memory_sync_command_id(7, "mem-1", ts, p_changed);
        assert_ne!(id1, id_changed, "same-ms changed payload must differ");

        let mut p_ver = p1.clone();
        p_ver.insert("expected_version".into(), json!(1));
        let (_, id_ver) = flat_memory_sync_command_id(7, "mem-1", ts, p_ver);
        assert_ne!(id1, id_ver, "expected_version must affect cmd_id");

        let (_, id_owner) = flat_memory_sync_command_id(8, "mem-1", ts, p1.clone());
        assert_ne!(
            id1, id_owner,
            "owner_user_id must affect cmd_id even without user_id field"
        );

        let mut p_tenant = p1.clone();
        p_tenant.insert("tenant_id".into(), json!(3));
        let (_, id_tenant) = flat_memory_sync_command_id(7, "mem-1", ts, p_tenant);
        assert_ne!(id1, id_tenant, "tenant_id must affect cmd_id");

        let (_, id_other_ts) = flat_memory_sync_command_id(7, "mem-1", ts + 1, p1.clone());
        assert_ne!(id1, id_other_ts, "differing timestamp must differ");

        let long_id = "记".repeat(100);
        let (_, long_cmd1) = flat_memory_sync_command_id(7, &long_id, ts, p1.clone());
        let (_, long_cmd2) = flat_memory_sync_command_id(7, &long_id, ts, p1.clone());
        let (_, long_cmd_owner) = flat_memory_sync_command_id(8, &long_id, ts, p1.clone());
        assert_eq!(long_cmd1, long_cmd2);
        assert_ne!(long_cmd1, long_cmd_owner);
        assert!(long_cmd1.len() <= 200);
        assert!(long_cmd1.chars().count() <= 200);
        assert!(!long_cmd1.as_bytes().contains(&0));

        let (_, nul_cmd) = flat_memory_sync_command_id(7, "mem\0bad", ts, p1);
        assert!(nul_cmd.len() <= 200);
        assert!(!nul_cmd.as_bytes().contains(&0));
    }

    #[test]
    fn flat_memory_delete_command_id_preserves_short_and_bounds_overflow_or_control() {
        let max_len = crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
        let ts = 1_765_967_755_118u64;
        assert_eq!(
            flat_memory_delete_command_id(7, "mem-1", 0, ts),
            "front-mem-del:7:mem-1:0:1765967755118"
        );
        assert_eq!(
            flat_memory_delete_command_id(7, "mem-1", 1, ts),
            "front-mem-del:7:mem-1:1:1765967755118"
        );

        let long_ascii = "m".repeat(220);
        let long_utf8 = "记".repeat(80);
        for val in [long_ascii.as_str(), long_utf8.as_str()] {
            let id0 = flat_memory_delete_command_id(7, val, 0, ts);
            let id1 = flat_memory_delete_command_id(7, val, 1, ts);
            let id_owner = flat_memory_delete_command_id(8, val, 0, ts);
            let id_ts = flat_memory_delete_command_id(7, val, 0, ts + 1);
            assert_eq!(id0, flat_memory_delete_command_id(7, val, 0, ts));
            assert_ne!(id0, id1);
            assert_ne!(id0, id_owner);
            assert_ne!(id0, id_ts);
            assert!(id0.len() <= max_len, "{id0:?}");
            assert!(!id0.bytes().any(|b| b.is_ascii_control()), "{id0:?}");
        }

        for bad in ["mem\r1", "mem\n1", "mem\x001"] {
            let id = flat_memory_delete_command_id(7, bad, 0, ts);
            assert!(id.len() <= max_len, "{id:?}");
            assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
        }
    }

    #[test]
    fn flat_memory_sync_command_id_hashes_ascii_control_bytes() {
        let mut payload = Map::new();
        payload.insert("namespace".into(), json!(OWNER_MEMORY_NAMESPACE));
        payload.insert("key".into(), json!("7:mem-safe"));
        payload.insert("value".into(), json!({"id": "mem-safe", "body": "ok"}));
        let ts = 1_765_967_755_118u64;

        let (_, ok_id) = flat_memory_sync_command_id(7, "mem-safe", ts, payload.clone());
        let ok_suffix = ok_id
            .strip_prefix("front-mem-sync:7:mem-safe:1765967755118:")
            .expect("valid short ASCII id must be preserved verbatim");
        assert_eq!(ok_suffix.len(), 16);
        assert!(ok_suffix
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        for bad in ["mem\n1", "mem\r1", "mem\x001", "mem\x7f1"] {
            let (_, cmd_id) = flat_memory_sync_command_id(7, bad, ts, payload.clone());
            assert!(cmd_id.len() <= 200, "bad={bad:?} cmd_id={cmd_id:?}");
            assert!(
                !cmd_id.bytes().any(|b| b.is_ascii_control()),
                "bad={bad:?} cmd_id={cmd_id:?}"
            );
            assert!(!cmd_id.contains(bad), "bad={bad:?} cmd_id={cmd_id:?}");
            let digest = cmd_id
                .strip_prefix("front-mem-sync:7:1765967755118:")
                .unwrap_or_else(|| panic!("bad={bad:?} must use hashed fallback, got {cmd_id:?}"));
            assert_eq!(digest.len(), 64, "bad={bad:?} cmd_id={cmd_id:?}");
            assert!(digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
    }

    #[test]
    fn load_front_embedding_config_rejects_symlink_and_oversized_and_reads_normal() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();

        // Missing files return None.
        assert!(load_front_embedding_config(&data_dir).is_none());

        let valid_json = r#"{"embedding_base_url":"https://embed.example/v1/","embedding_model":"text-embed-3","embedding_api_key":"secret"}"#;

        // Normal file in config/server_config.json loads cleanly.
        let cfg_path = data_dir.join("config").join("server_config.json");
        std::fs::write(&cfg_path, valid_json).unwrap();
        let loaded = load_front_embedding_config(&data_dir).expect("normal config must load");
        assert_eq!(loaded.base_url, "https://embed.example/v1");
        assert_eq!(loaded.model, "text-embed-3");
        assert_eq!(loaded.api_key.as_deref(), Some("secret"));
        std::fs::remove_file(&cfg_path).unwrap();

        // Fallback data_dir/server_config.json loads when config/server_config.json is absent.
        let root_cfg = data_dir.join("server_config.json");
        std::fs::write(&root_cfg, valid_json).unwrap();
        assert!(load_front_embedding_config(&data_dir).is_some());
        std::fs::remove_file(&root_cfg).unwrap();

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) valid JSON is rejected.
        let prefix =
            r#"{"embedding_base_url":"https://embed.example/v1","embedding_model":"m","pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&cfg_path, format!("{prefix}{pad}{suffix}")).unwrap();
        assert!(
            load_front_embedding_config(&data_dir).is_none(),
            "oversized server_config.json must be rejected"
        );
        std::fs::remove_file(&cfg_path).unwrap();

        // Symlinked config files are rejected.
        #[cfg(unix)]
        {
            let target = tmp.path().join("outside.json");
            std::fs::write(&target, valid_json).unwrap();
            std::os::unix::fs::symlink(&target, &cfg_path).unwrap();
            assert!(
                load_front_embedding_config(&data_dir).is_none(),
                "symlinked config/server_config.json must be rejected"
            );
            std::fs::remove_file(&cfg_path).unwrap();

            std::os::unix::fs::symlink(&target, &root_cfg).unwrap();
            assert!(
                load_front_embedding_config(&data_dir).is_none(),
                "symlinked server_config.json must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_front_embedding_config_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let fifo = cfg_dir.join("server_config.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let data_dir = tmp.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(load_front_embedding_config(&data_dir).is_none());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(is_none) => {
                let _ = handle.join();
                assert!(is_none, "FIFO server_config.json must be rejected");
            }
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = handle.join();
                panic!("load_front_embedding_config blocked on FIFO");
            }
        }
    }
}
