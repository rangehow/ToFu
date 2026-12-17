//! Native Rust HTTP routes for Portable Repo-Native Project Memory (`.tofu/memory/`):
//! - `GET`  `/api/v4/project/memory`
//! - `POST` `/api/v4/project/memory`
//! - `POST` `/api/v4/project/memory/sync`
//! - `GET`  `/api/v4/project/memory/export`
//! - `POST` `/api/v4/project/memory/import`
//!
//! Authority: `contracts/project_memory_v1.schema.json`, `docs/PROJECT_MEMORY.md`.

use super::*;
use std::collections::BTreeMap;
use tofu_memory::project_memory::compaction::{
    ArchiveSnapshotInput, CrystallizeReport, EpisodeCrystallizeInput, EraCrystallizeInput,
};
use tofu_memory::project_memory::portable::PortableProjectMemoryBundle;
use tofu_memory::project_memory::{
    compute_source_fingerprint, ActorClass, CreateMemoryRequest, EvidenceAnchor, GitMode,
    MemoryKind, MemoryStatus, ProjectMemoryError, ProjectMemorySnapshot, ProjectMemoryStore,
    ReviewState, TrustClass, UpdateMemoryRequest, UpdateStateRequest, Visibility,
};

fn pm_ui_rule_command_id(owner: i64, conv_id: &str, nonce: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "pm-ui-rule",
        owner,
        format!("pm-ui-rule:{owner}:{conv_id}:{nonce}"),
        &[conv_id, nonce],
    )
}

fn pm_seed_rule_command_id(owner: i64, conv_id: &str, rule_key: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "pm-seed-rule",
        owner,
        format!("pm-seed-rule:{owner}:{conv_id}:0:{rule_key}"),
        &[conv_id, "0", rule_key],
    )
}

fn map_memory_error(
    method: &Method,
    path: &str,
    request_id: &str,
    err: ProjectMemoryError,
) -> Response<BoxBody> {
    let code = err.code();
    let msg = err.to_string();
    match err {
        ProjectMemoryError::BadRequest(_) | ProjectMemoryError::SecretRefused(_) => {
            v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                code,
                &msg,
                path,
                request_id,
            )
        }
        ProjectMemoryError::ForbiddenOwnerLocked(_) => {
            v4_problem_with_code(method, StatusCode::FORBIDDEN, code, &msg, path, request_id)
        }
        ProjectMemoryError::Conflict(_) => {
            v4_problem_with_code(method, StatusCode::CONFLICT, code, &msg, path, request_id)
        }
        ProjectMemoryError::NotFound(_) => {
            v4_problem_with_code(method, StatusCode::NOT_FOUND, code, &msg, path, request_id)
        }
        ProjectMemoryError::Io(_) => v4_internal_error(method, &msg, path, request_id),
    }
}

fn resolve_existing_project_dir(raw: &str) -> Result<PathBuf, ProjectMemoryError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > BROWSE_PATH_MAX_CHARS {
        return Err(ProjectMemoryError::BadRequest(
            "path is required and must be <= 4096 characters".to_owned(),
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_dir() {
        return Err(ProjectMemoryError::NotFound(format!(
            "project directory does not exist: {trimmed}"
        )));
    }
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

fn snapshot_to_json(
    project_path: &Path,
    initialized: bool,
    bound_coordinator_id: Option<&str>,
    snap: &ProjectMemorySnapshot,
) -> Value {
    let active_count = snap.items.iter().filter(|i| i.is_active()).count();
    let pending_count = snap
        .items
        .iter()
        .filter(|i| i.is_active() && i.review_state == ReviewState::Pending)
        .count();
    let inactive_count = snap.items.len().saturating_sub(active_count);
    json!({
        "projectPath": project_path.to_string_lossy(),
        "initialized": initialized,
        "boundCoordinatorConversationId": bound_coordinator_id,
        "counts": {
            "active": active_count,
            "pendingReview": pending_count,
            "inactive": inactive_count,
            "rules": snap.rules.len(),
            "trash": snap.trash_items.len(),
            "stale": snap.stale_anchors_by_id.len(),
        },
        "manifest": snap.manifest,
        "state": snap.state,
        "rules": snap.rules,
        "items": snap.items,
        "tombstones": snap.tombstones,
        "trashItems": snap.trash_items,
        "staleAnchorsById": snap.stale_anchors_by_id,
    })
}

fn json_string_list(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_u64_pair(val: Option<&Value>) -> [u64; 2] {
    let Some(arr) = val.and_then(Value::as_array) else {
        return [0, 0];
    };
    [
        arr.first().and_then(Value::as_u64).unwrap_or(0),
        arr.get(1).and_then(Value::as_u64).unwrap_or(0),
    ]
}

pub(super) async fn handle_project_memory_get(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(raw_project) = query_param(query, "path") else {
        return v4_bad_request(method, "path query parameter is required", path, request_id);
    };
    let project_dir = match resolve_existing_project_dir(&raw_project) {
        Ok(dir) => dir,
        Err(err) => return map_memory_error(method, path, request_id, err),
    };
    let include_staleness = query_param(query, "staleness")
        .map(|v| !matches!(v.as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    let bound_conv =
        coordinator_conversation_id(routes, owner, &project_dir.to_string_lossy()).await;

    let dir_clone = project_dir.clone();
    let result = crate::spawn_blocking(move || {
        let store = ProjectMemoryStore::new(&dir_clone);
        let initialized = store.exists();
        let snap = store.snapshot(include_staleness)?;
        Ok::<(bool, ProjectMemorySnapshot), ProjectMemoryError>((initialized, snap))
    })
    .await;

    match result {
        Ok(Ok((initialized, snap))) => {
            let payload = snapshot_to_json(&project_dir, initialized, bound_conv.as_deref(), &snap);
            v4_conditional_read_response(method, headers, &payload, request_id)
        }
        Ok(Err(err)) => map_memory_error(method, path, request_id, err),
        Err(join_err) => v4_internal_error(method, &join_err.to_string(), path, request_id),
    }
}

pub(super) async fn handle_project_memory_mutate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let obj = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_project = obj
        .get("path")
        .or_else(|| obj.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_dir = match resolve_existing_project_dir(raw_project) {
        Ok(dir) => dir,
        Err(err) => return map_memory_error(method, path, request_id, err),
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if action.is_empty() {
        return v4_bad_request(method, "action is required", path, request_id);
    }

    let bound_conv =
        coordinator_conversation_id(routes, owner, &project_dir.to_string_lossy()).await;
    let body_obj = obj;
    let dir_clone = project_dir.clone();
    let action_clone = action.clone();
    let bound_clone = bound_conv.clone();

    let mutation_res = crate::spawn_blocking(move || -> Result<(Value, ProjectMemorySnapshot, Option<(String, Option<String>)>), ProjectMemoryError> {
        let store = ProjectMemoryStore::new(&dir_clone);
        let mut rule_mirror: Option<(String, Option<String>)> = None;
        let result_val = match action_clone.as_str() {
            "create" => {
                let kind = body_obj
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MemoryKind::parse)
                    .unwrap_or(MemoryKind::Decision);
                let title = body_obj
                    .get("title")
                    .or_else(|| body_obj.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let body_text = body_obj
                    .get("body")
                    .or_else(|| body_obj.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let item = store.create_item(CreateMemoryRequest {
                    id: body_obj.get("id").and_then(Value::as_str).map(str::to_owned),
                    kind,
                    title,
                    summary: body_obj
                        .get("summary")
                        .or_else(|| body_obj.get("description"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    body: body_text,
                    tags: json_string_list(body_obj.get("tags")),
                    related_paths: json_string_list(
                        body_obj.get("relatedPaths").or_else(|| body_obj.get("related_paths")),
                    ),
                    evidence: Vec::new(),
                    trust: body_obj
                        .get("trust")
                        .and_then(Value::as_str)
                        .and_then(TrustClass::parse),
                    review_state: Some(ReviewState::Confirmed),
                    visibility: Some(Visibility::RepoShared),
                    supersedes_id: body_obj
                        .get("supersedesId")
                        .or_else(|| body_obj.get("supersedes_id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    source_fingerprint: None,
                    author_agent: Some("owner-ui".to_owned()),
                    actor: ActorClass::Owner,
                })?;
                serde_json::to_value(item).unwrap_or(Value::Null)
            }
            "update" => {
                let id = body_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("id is required".into()))?;
                let req = UpdateMemoryRequest {
                    expected_revision: body_obj
                        .get("expectedRevision")
                        .or_else(|| body_obj.get("expected_revision"))
                        .and_then(Value::as_u64),
                    title: body_obj.get("title").and_then(Value::as_str).map(str::to_owned),
                    summary: body_obj
                        .get("summary")
                        .or_else(|| body_obj.get("description"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    body: body_obj
                        .get("body")
                        .or_else(|| body_obj.get("content"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    tags: body_obj.get("tags").map(|v| json_string_list(Some(v))),
                    related_paths: body_obj
                        .get("relatedPaths")
                        .or_else(|| body_obj.get("related_paths"))
                        .map(|v| json_string_list(Some(v))),
                    evidence: None,
                    status: body_obj
                        .get("status")
                        .and_then(Value::as_str)
                        .and_then(MemoryStatus::parse),
                    status_reason: body_obj
                        .get("statusReason")
                        .or_else(|| body_obj.get("status_reason"))
                        .or_else(|| body_obj.get("reason"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    superseded_by: body_obj
                        .get("supersededBy")
                        .or_else(|| body_obj.get("superseded_by"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    trust: body_obj
                        .get("trust")
                        .and_then(Value::as_str)
                        .and_then(TrustClass::parse),
                    review_state: body_obj
                        .get("reviewState")
                        .or_else(|| body_obj.get("review_state"))
                        .and_then(Value::as_str)
                        .and_then(ReviewState::parse),
                    owner_locked: body_obj
                        .get("ownerLocked")
                        .or_else(|| body_obj.get("owner_locked"))
                        .and_then(Value::as_bool),
                };
                let item = store.update_item(id, req, ActorClass::Owner)?;
                serde_json::to_value(item).unwrap_or(Value::Null)
            }
            "confirm" => {
                let id = body_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("id is required".into()))?;
                let expected = body_obj
                    .get("expectedRevision")
                    .or_else(|| body_obj.get("expected_revision"))
                    .and_then(Value::as_u64);
                let owner_stated = body_obj
                    .get("ownerStated")
                    .or_else(|| body_obj.get("owner_stated"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let item = store.confirm_item(id, expected, owner_stated)?;
                serde_json::to_value(item).unwrap_or(Value::Null)
            }
            "supersede" => {
                let old_id = body_obj
                    .get("id")
                    .or_else(|| body_obj.get("supersedesId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("id is required".into()))?;
                let kind = body_obj
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(MemoryKind::parse)
                    .or_else(|| store.get_item(old_id).ok().flatten().map(|i| i.kind))
                    .unwrap_or(MemoryKind::Decision);
                let res = store.supersede_item(
                    old_id,
                    CreateMemoryRequest {
                        id: body_obj.get("newId").and_then(Value::as_str).map(str::to_owned),
                        kind,
                        title: body_obj
                            .get("title")
                            .or_else(|| body_obj.get("newTitle"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        summary: body_obj.get("summary").and_then(Value::as_str).map(str::to_owned),
                        body: body_obj
                            .get("body")
                            .or_else(|| body_obj.get("newBody"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        tags: json_string_list(body_obj.get("tags")),
                        related_paths: json_string_list(
                            body_obj.get("relatedPaths").or_else(|| body_obj.get("related_paths")),
                        ),
                        evidence: Vec::new(),
                        trust: Some(TrustClass::OwnerStated),
                        review_state: Some(ReviewState::Confirmed),
                        visibility: Some(Visibility::RepoShared),
                        supersedes_id: Some(old_id.to_owned()),
                        source_fingerprint: None,
                        author_agent: Some("owner-ui".to_owned()),
                        actor: ActorClass::Owner,
                    },
                    body_obj.get("reason").and_then(Value::as_str).map(str::to_owned),
                )?;
                json!({
                    "created": res.created,
                    "superseded": res.superseded,
                })
            }
            "delete" => {
                let id = body_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("id is required".into()))?;
                let expected = body_obj
                    .get("expectedRevision")
                    .or_else(|| body_obj.get("expected_revision"))
                    .and_then(Value::as_u64);
                let reason = body_obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("deleted by owner");
                let res = store.delete_item(id, expected, reason, ActorClass::Owner)?;
                json!({
                    "id": res.id,
                    "alreadyDeleted": res.already_deleted,
                    "tombstone": res.tombstone,
                })
            }
            "restore" => {
                let id = body_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("id is required".into()))?;
                let item = store.restore_item(id, ActorClass::Owner)?;
                serde_json::to_value(item).unwrap_or(Value::Null)
            }
            "purge" => {
                let id = body_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("id is required".into()))?;
                let forget = body_obj
                    .get("forgetTombstone")
                    .or_else(|| body_obj.get("forget_tombstone"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                store.purge_item(id, forget, ActorClass::Owner)?;
                json!({ "id": id, "purged": true, "forgotTombstone": forget })
            }
            "state" => {
                let req = UpdateStateRequest {
                    expected_revision: body_obj
                        .get("expectedRevision")
                        .or_else(|| body_obj.get("expected_revision"))
                        .and_then(Value::as_u64),
                    objective: body_obj.get("objective").and_then(Value::as_str).map(str::to_owned),
                    active_focus: body_obj
                        .get("activeFocus")
                        .or_else(|| body_obj.get("active_focus"))
                        .map(|v| json_string_list(Some(v))),
                    open_threads: body_obj
                        .get("openThreads")
                        .or_else(|| body_obj.get("open_threads"))
                        .map(|v| json_string_list(Some(v))),
                    blockers: body_obj.get("blockers").map(|v| json_string_list(Some(v))),
                    recent_milestones: body_obj
                        .get("recentMilestones")
                        .or_else(|| body_obj.get("recent_milestones"))
                        .map(|v| json_string_list(Some(v))),
                    compaction_snapshot: body_obj
                        .get("compactionSnapshot")
                        .or_else(|| body_obj.get("compaction_snapshot"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                };
                let state = store.update_state(req, ActorClass::Owner)?;
                serde_json::to_value(state).unwrap_or(Value::Null)
            }
            "rule" => {
                let key = body_obj
                    .get("key")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProjectMemoryError::BadRequest("key is required".into()))?;
                let op = body_obj
                    .get("op")
                    .and_then(Value::as_str)
                    .unwrap_or("set")
                    .trim()
                    .to_ascii_lowercase();
                let val_opt = if op == "remove" {
                    None
                } else {
                    let val = body_obj
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            ProjectMemoryError::BadRequest("non-empty value is required for rule op=set".into())
                        })?;
                    Some(val.to_owned())
                };
                let rules = store.mutate_rule(
                    key,
                    val_opt.as_deref(),
                    ActorClass::Owner,
                    bound_clone.as_deref(),
                )?;
                rule_mirror = Some((key.to_owned(), val_opt));
                json!({ "key": key, "rules": rules })
            }
            "git_mode" => {
                let mode_str = body_obj
                    .get("gitMode")
                    .or_else(|| body_obj.get("git_mode"))
                    .and_then(Value::as_str)
                    .unwrap_or("tracked");
                let mode = GitMode::parse(mode_str).ok_or_else(|| {
                    ProjectMemoryError::BadRequest(format!("invalid git_mode {mode_str:?}"))
                })?;
                let manifest = store.set_git_mode(mode)?;
                serde_json::to_value(manifest).unwrap_or(Value::Null)
            }
            "init_agents_link" => {
                let added = store.init_agents_md_link()?;
                json!({ "added": added })
            }
            other => {
                return Err(ProjectMemoryError::BadRequest(format!(
                    "unknown action {other:?}"
                )));
            }
        };
        let snap = store.snapshot(true)?;
        Ok((result_val, snap, rule_mirror))
    })
    .await;

    match mutation_res {
        Ok(Ok((result_val, snap, rule_mirror))) => {
            // Mirror owner rule edits into the live bound Coordinator's RuleBoard best-effort.
            let mut rule_board_mirror: Option<Value> = None;
            if let (Some((rule_key, rule_val)), Some(conv_id)) =
                (rule_mirror, bound_conv.as_deref())
            {
                let mut payload = Map::new();
                payload.insert("owner_user_id".to_owned(), json!(owner));
                payload.insert("conversation_id".to_owned(), json!(conv_id));
                payload.insert("frame_id".to_owned(), json!(0));
                payload.insert(
                    "op".to_owned(),
                    json!(if rule_val.is_some() { "set" } else { "remove" }),
                );
                payload.insert("key".to_owned(), json!(rule_key));
                if let Some(v) = rule_val {
                    payload.insert("value".to_owned(), json!(v));
                }
                payload.insert("updated_by_seq".to_owned(), json!(0));
                let nonce = random_hex(6).unwrap_or_else(|_| now_millis().to_string());
                let cmd_id = pm_ui_rule_command_id(owner, conv_id, &nonce);
                match routes
                    .command("turn.rule_board.mutate", payload, Some(cmd_id))
                    .await
                {
                    Ok(_) => {
                        rule_board_mirror = Some(json!({ "status": "synced" }));
                    }
                    Err(err) if err.code == "database_unsupported" => {
                        rule_board_mirror = Some(json!({
                            "status": "unsupported",
                            "code": "database_unsupported",
                            "detail": "Live RuleBoard mirroring is unsupported by the active storage backend; rule saved in .tofu/memory/.",
                        }));
                    }
                    Err(err) => {
                        rule_board_mirror = Some(json!({
                            "status": "degraded",
                            "code": err.code,
                            "detail": err.message,
                        }));
                    }
                }
            }
            let snapshot_json = snapshot_to_json(&project_dir, true, bound_conv.as_deref(), &snap);
            let mut body_obj = Map::new();
            body_obj.insert("action".to_owned(), json!(action));
            body_obj.insert("result".to_owned(), result_val);
            body_obj.insert("snapshot".to_owned(), snapshot_json);
            if let Some(mirror) = rule_board_mirror {
                body_obj.insert("ruleBoardMirror".to_owned(), mirror);
            }
            v4_json_response(method, StatusCode::OK, &Value::Object(body_obj), request_id)
        }
        Ok(Err(err)) => map_memory_error(method, path, request_id, err),
        Err(join_err) => v4_internal_error(method, &join_err.to_string(), path, request_id),
    }
}

pub(super) async fn handle_project_memory_sync(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let obj = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_project = obj
        .get("path")
        .or_else(|| obj.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_dir = match resolve_existing_project_dir(raw_project) {
        Ok(dir) => dir,
        Err(err) => return map_memory_error(method, path, request_id, err),
    };
    let explicit_conv = obj
        .get("conversationId")
        .or_else(|| obj.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let conv_id = match explicit_conv {
        Some(id) => Some(id),
        None => coordinator_conversation_id(routes, owner, &project_dir.to_string_lossy()).await,
    };

    // Read current sync watermark so we fetch strictly O(delta) episodes/eras.
    let dir_for_wm = project_dir.clone();
    let conv_for_wm = conv_id.clone();
    let (after_ep, after_era) = crate::spawn_blocking(move || {
        let store = ProjectMemoryStore::new(&dir_for_wm);
        let _ = store.adopt_legacy_flat_memories();
        let wm = conv_for_wm.as_deref().and_then(|cid| {
            store
                .read_manifest()
                .ok()
                .flatten()
                .and_then(|m| m.synced_conversations.get(cid).cloned())
        });
        (
            wm.as_ref().map(|w| w.last_episode_id).unwrap_or(0),
            wm.as_ref().map(|w| w.last_era_id).unwrap_or(0),
        )
    })
    .await
    .unwrap_or((0, 0));

    let mut archive_snapshot: Option<ArchiveSnapshotInput> = None;
    let mut fallback_archives: Vec<(String, String)> = Vec::new();
    let mut should_seed_rules = false;
    let mut storage_sync_status: Option<Value> = None;

    if let Some(ref cid) = conv_id {
        let mut load_payload = Map::new();
        load_payload.insert("owner_user_id".to_owned(), json!(owner));
        load_payload.insert("conversation_id".to_owned(), json!(cid));
        load_payload.insert("frame_id".to_owned(), json!(0));
        load_payload.insert("kind".to_owned(), json!("archive_snapshot"));
        load_payload.insert("after_episode_id".to_owned(), json!(after_ep));
        load_payload.insert("after_era_id".to_owned(), json!(after_era));

        match routes
            .query("turn.compaction.load_slice", load_payload)
            .await
        {
            Ok(reply) => {
                let episodes: Vec<EpisodeCrystallizeInput> = reply
                    .get("episodes")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|ep| EpisodeCrystallizeInput {
                                conversation_id: cid.clone(),
                                episode_id: ep
                                    .get("episode_id")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                covered_seq_range: parse_u64_pair(ep.get("covered_seq_range")),
                                objective_narrative: ep
                                    .get("objective_narrative")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                pinned_decisions: json_string_list(ep.get("pinned_decisions")),
                                rejected_alternatives: json_string_list(
                                    ep.get("rejected_alternatives"),
                                ),
                                touched_files_and_symbols: json_string_list(
                                    ep.get("touched_files_and_symbols"),
                                ),
                                unresolved_threads: json_string_list(ep.get("unresolved_threads")),
                                anchor_terms: json_string_list(ep.get("anchor_terms")),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let eras: Vec<EraCrystallizeInput> = reply
                    .get("eras")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|era| EraCrystallizeInput {
                                conversation_id: cid.clone(),
                                era_id: era.get("era_id").and_then(Value::as_u64).unwrap_or(0),
                                covered_episode_range: parse_u64_pair(
                                    era.get("covered_episode_range"),
                                ),
                                covered_seq_range: parse_u64_pair(era.get("covered_seq_range")),
                                macro_summary: era
                                    .get("macro_summary")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                global_milestones: json_string_list(era.get("global_milestones")),
                                anchor_terms: json_string_list(era.get("anchor_terms")),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut rule_board = BTreeMap::new();
                if let Some(map) = reply.get("rule_board").and_then(Value::as_object) {
                    for (k, v) in map {
                        if let Some(s) = v.as_str() {
                            rule_board.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                let rule_board_revision = reply
                    .get("rule_board_revision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                should_seed_rules = rule_board.is_empty() && rule_board_revision == 0;
                archive_snapshot = Some(ArchiveSnapshotInput {
                    conversation_id: cid.clone(),
                    episodes,
                    eras,
                    rule_board,
                    rule_board_revision,
                });
            }
            Err(load_err) => {
                // Fallback for SQL Sidecar or older authority where
                // `turn.compaction.load_slice` is unsupported: read `compaction_archive.list`.
                let load_unsupported = load_err.code == "database_unsupported";
                let mut list_payload = Map::new();
                list_payload.insert("conversation_id".to_owned(), json!(cid));
                list_payload.insert("limit".to_owned(), json!(5));
                match routes.query("compaction_archive.list", list_payload).await {
                    Ok(archives) => {
                        let rows = archives
                            .as_array()
                            .or_else(|| archives.get("items").and_then(Value::as_array))
                            .or_else(|| archives.get("archives").and_then(Value::as_array))
                            .cloned()
                            .unwrap_or_default();
                        for row in rows {
                            let summary = row
                                .get("summary")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            if summary.chars().count() >= 20 {
                                let aid = row
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("latest")
                                    .to_owned();
                                fallback_archives.push((aid, summary.to_owned()));
                            }
                        }
                        if load_unsupported {
                            storage_sync_status = Some(json!({
                                "status": "degraded",
                                "mode": "fallback_compaction_archive",
                                "code": "database_unsupported",
                                "detail": "Online compaction slices are unsupported by the active storage backend; fell back to compaction_archive.list.",
                            }));
                        }
                    }
                    Err(archive_err) => {
                        let code = if load_unsupported {
                            "database_unsupported"
                        } else {
                            archive_err.code.as_str()
                        };
                        storage_sync_status = Some(json!({
                            "status": if code == "database_unsupported" { "unsupported" } else { "degraded" },
                            "mode": "local_only",
                            "code": code,
                            "detail": if code == "database_unsupported" {
                                "Compaction slice sync is unsupported by the active storage backend; returned local .tofu/memory/ snapshot."
                            } else {
                                archive_err.message.as_str()
                            },
                        }));
                    }
                }
            }
        }
    }

    let dir_clone = project_dir.clone();
    let conv_clone = conv_id.clone();
    let sync_res = crate::spawn_blocking(
        move || -> Result<(CrystallizeReport, ProjectMemorySnapshot), ProjectMemoryError> {
            let store = ProjectMemoryStore::new(&dir_clone);
            let report = if let Some(snap_in) = archive_snapshot {
                store.crystallize_archive_snapshot(&snap_in)?
            } else {
                let mut r = CrystallizeReport::default();
                store.ensure_initialized()?;
                if let Some(cid) = conv_clone.as_deref() {
                    for (aid, summary) in fallback_archives {
                        let fp = compute_source_fingerprint(
                            "compaction_archive",
                            &format!("{cid}:{aid}:{summary}"),
                        );
                        match store.create_item(CreateMemoryRequest {
                            id: None,
                            kind: MemoryKind::Digest,
                            title: format!("Compaction Archive Digest ({aid})"),
                            summary: None,
                            body: summary,
                            tags: vec!["compaction-archive".to_owned()],
                            related_paths: Vec::new(),
                            evidence: vec![EvidenceAnchor {
                                kind: "conversation_origin".to_owned(),
                                r#ref: Some(aid),
                                path: None,
                                sha256: None,
                                conversation_id: Some(cid.to_owned()),
                                turn_range: None,
                                seq_range: None,
                                episode_id: None,
                                era_id: None,
                                note: None,
                            }],
                            trust: Some(TrustClass::Inferred),
                            review_state: Some(ReviewState::Pending),
                            visibility: Some(Visibility::RepoShared),
                            supersedes_id: None,
                            source_fingerprint: Some(fp),
                            author_agent: Some("tofu-online-compaction".to_owned()),
                            actor: ActorClass::Compaction,
                        }) {
                            Ok(item) => r.created_ids.push(item.id),
                            Err(ProjectMemoryError::ForbiddenOwnerLocked(_)) => {
                                r.skipped_tombstoned += 1
                            }
                            Err(ProjectMemoryError::SecretRefused(_)) => r.skipped_secret += 1,
                            Err(_) => r.skipped_duplicate += 1,
                        }
                    }
                }
                r
            };
            let snap = store.snapshot(true)?;
            Ok((report, snap))
        },
    )
    .await;

    match sync_res {
        Ok(Ok((report, snap))) => {
            let mut rule_board_mirror: Option<Value> = None;
            if should_seed_rules {
                if let Some(cid) = conv_id.as_deref() {
                    let mut seeded = 0usize;
                    let mut unsupported = false;
                    let mut degraded_err: Option<(String, String)> = None;
                    for rule in &snap.rules {
                        let mut payload = Map::new();
                        payload.insert("owner_user_id".to_owned(), json!(owner));
                        payload.insert("conversation_id".to_owned(), json!(cid));
                        payload.insert("frame_id".to_owned(), json!(0));
                        payload.insert("op".to_owned(), json!("set"));
                        payload.insert("key".to_owned(), json!(rule.key));
                        payload.insert("value".to_owned(), json!(rule.value));
                        payload.insert("updated_by_seq".to_owned(), json!(0));
                        let cmd_id = pm_seed_rule_command_id(owner, cid, &rule.key);
                        match routes
                            .command("turn.rule_board.mutate", payload, Some(cmd_id))
                            .await
                        {
                            Ok(_) => seeded += 1,
                            Err(err) if err.code == "database_unsupported" => {
                                unsupported = true;
                                break;
                            }
                            Err(err) => {
                                degraded_err = Some((err.code, err.message));
                                break;
                            }
                        }
                    }
                    if unsupported {
                        rule_board_mirror = Some(json!({
                            "status": "unsupported",
                            "code": "database_unsupported",
                            "seeded": seeded,
                            "detail": "Live RuleBoard seeding is unsupported by the active storage backend.",
                        }));
                    } else if let Some((code, detail)) = degraded_err {
                        rule_board_mirror = Some(json!({
                            "status": "degraded",
                            "code": code,
                            "seeded": seeded,
                            "detail": detail,
                        }));
                    }
                }
            }
            let snapshot_json = snapshot_to_json(&project_dir, true, conv_id.as_deref(), &snap);
            let mut body_obj = Map::new();
            body_obj.insert("conversationId".to_owned(), json!(conv_id));
            body_obj.insert("report".to_owned(), json!(report));
            body_obj.insert("snapshot".to_owned(), snapshot_json);
            if let Some(sync_status) = storage_sync_status {
                body_obj.insert("storageSync".to_owned(), sync_status);
            }
            if let Some(mirror) = rule_board_mirror {
                body_obj.insert("ruleBoardMirror".to_owned(), mirror);
            }
            v4_json_response(method, StatusCode::OK, &Value::Object(body_obj), request_id)
        }
        Ok(Err(err)) => map_memory_error(method, path, request_id, err),
        Err(join_err) => v4_internal_error(method, &join_err.to_string(), path, request_id),
    }
}

pub(super) async fn handle_project_memory_export(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    _headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let Some(raw_project) = query_param(query, "path") else {
        return v4_bad_request(method, "path query parameter is required", path, request_id);
    };
    let project_dir = match resolve_existing_project_dir(&raw_project) {
        Ok(dir) => dir,
        Err(err) => return map_memory_error(method, path, request_id, err),
    };
    let source_label = query_param(query, "sourceLabel");
    let res = crate::spawn_blocking(move || {
        ProjectMemoryStore::new(&project_dir).export_bundle(source_label.as_deref())
    })
    .await;

    match res {
        Ok(Ok(bundle)) => {
            let body_json = json!({ "bundle": bundle });
            v4_json_response(method, StatusCode::OK, &body_json, request_id)
        }
        Ok(Err(err)) => map_memory_error(method, path, request_id, err),
        Err(join_err) => v4_internal_error(method, &join_err.to_string(), path, request_id),
    }
}

pub(super) async fn handle_project_memory_import(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let obj = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let raw_project = obj
        .get("path")
        .or_else(|| obj.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let project_dir = match resolve_existing_project_dir(raw_project) {
        Ok(dir) => dir,
        Err(err) => return map_memory_error(method, path, request_id, err),
    };
    let Some(bundle_val) = obj.get("bundle") else {
        return v4_bad_request(method, "bundle field is required", path, request_id);
    };
    let bundle: PortableProjectMemoryBundle = match serde_json::from_value(bundle_val.clone()) {
        Ok(b) => b,
        Err(err) => {
            return v4_bad_request(
                method,
                &format!("invalid portable bundle JSON: {err}"),
                path,
                request_id,
            )
        }
    };
    let bound_conv =
        coordinator_conversation_id(routes, owner, &project_dir.to_string_lossy()).await;
    let dir_clone = project_dir.clone();
    let res = crate::spawn_blocking(move || {
        let store = ProjectMemoryStore::new(&dir_clone);
        let report = store.import_bundle(&bundle, ActorClass::Owner)?;
        let snap = store.snapshot(true)?;
        Ok::<_, ProjectMemoryError>((report, snap))
    })
    .await;

    match res {
        Ok(Ok((report, snap))) => {
            let snapshot_json = snapshot_to_json(&project_dir, true, bound_conv.as_deref(), &snap);
            let body_json = json!({
                "report": report,
                "snapshot": snapshot_json,
            });
            v4_json_response(method, StatusCode::OK, &body_json, request_id)
        }
        Ok(Err(err)) => map_memory_error(method, path, request_id, err),
        Err(join_err) => v4_internal_error(method, &join_err.to_string(), path, request_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;

    #[test]
    fn project_memory_rule_command_ids_preserve_short_and_bound_overflow_or_control() {
        assert_eq!(
            pm_ui_rule_command_id(7, "conv-1", "abc123"),
            "pm-ui-rule:7:conv-1:abc123"
        );
        assert_eq!(
            pm_seed_rule_command_id(7, "conv-1", "style.fmt"),
            "pm-seed-rule:7:conv-1:0:style.fmt"
        );

        let long_ascii = "r".repeat(220);
        let long_utf8 = "规".repeat(80);
        for val in [long_ascii.as_str(), long_utf8.as_str()] {
            let ui7 = pm_ui_rule_command_id(7, val, "abc123");
            let ui8 = pm_ui_rule_command_id(8, val, "abc123");
            let ui_nonce = pm_ui_rule_command_id(7, val, "def456");
            let seed7 = pm_seed_rule_command_id(7, val, "abc123");
            let seed8 = pm_seed_rule_command_id(8, val, "abc123");
            let seed_key = pm_seed_rule_command_id(7, "conv-1", val);
            assert_eq!(ui7, pm_ui_rule_command_id(7, val, "abc123"));
            assert_eq!(seed7, pm_seed_rule_command_id(7, val, "abc123"));
            assert_ne!(ui7, ui8);
            assert_ne!(ui7, ui_nonce);
            assert_ne!(seed7, seed8);
            assert_ne!(ui7, seed7);
            assert_ne!(seed7, seed_key);
            for id in [&ui7, &ui8, &seed7, &seed8, &seed_key] {
                assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
        }

        for bad in ["k\r1", "k\n1", "k\x001"] {
            let ui = pm_ui_rule_command_id(7, bad, "abc");
            let seed = pm_seed_rule_command_id(7, "conv-1", bad);
            for id in [&ui, &seed] {
                assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
            assert_ne!(ui, seed);
        }
    }
}
