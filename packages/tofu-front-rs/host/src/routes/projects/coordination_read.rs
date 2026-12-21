//! Coordination binding, coordinator reports, project mailbox messages, and budget read handlers.

use super::*;

pub(in crate::routes) struct CoordinationBinding {
    pub(super) project_path: String,
    pub(super) conversation_id: String,
    pub(super) revision: i64,
    pub(super) availability: &'static str,
}

impl CoordinationBinding {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "projectPath": self.project_path,
            "conversationId": self.conversation_id,
            "revision": self.revision,
            "availability": self.availability,
            "capabilities": {
                "assign": false,
                "sendMessage": false,
                "steerSubagent": true,
            },
        })
    }
}

pub(super) fn coordination_identity(
    owner: i64,
    raw_path: &str,
) -> Result<(String, String), ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "path must contain 1–4096 characters".to_owned(),
        ));
    }
    let normalized = normalize_project_path(trimmed);
    if normalized.is_empty() {
        return Err(ProjectRouteError::BadRequest("path is required".to_owned()));
    }
    let key = format!("{owner}:{}", sha256_hex(normalized.as_bytes()));
    Ok((normalized, key))
}

async fn conversation_settings(
    routes: &NativeRoutes,
    owner: i64,
    conv_id: &str,
) -> Result<Option<Map<String, Value>>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let raw = routes.query("conversation.get", payload).await?;
    let Some(doc) = raw.as_object() else {
        return Ok(None);
    };
    // Match `ConversationRepository.get`: settings live at top-level `settings`
    // or inside `metadata.settings`.
    let settings = doc
        .get("settings")
        .and_then(Value::as_object)
        .or_else(|| {
            doc.get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("settings"))
                .and_then(Value::as_object)
        })
        .cloned()
        .unwrap_or_default();
    Ok(Some(settings))
}

/// Parse one record from `router::QUESTIONS_NAMESPACE` into a live open-question
/// summary entry (`coordinationSummaryQuestion`) when owned by `owner` and not
/// answered, withdrawn, or default-accepted. Returns `(coordinator_id, guidance_id, entry)`.
pub(in crate::routes) fn parse_open_question_record(
    owner: i64,
    row: &Value,
) -> Option<(String, String, Value)> {
    let val = row.get("value").and_then(Value::as_object)?;
    if val.get("owner").and_then(is_strict_int) != Some(owner) {
        return None;
    }
    if super::super::router::json_truthy(val.get("answeredAt"))
        || super::super::router::json_truthy(val.get("withdrawnAt"))
        || super::super::router::json_truthy(val.get("defaultAcceptedAt"))
        || val
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| !matches!(s, "open" | "pending"))
    {
        return None;
    }
    let cid = val
        .get("coordinatorId")
        .or_else(|| val.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let gid = val
        .get("guidanceId")
        .or_else(|| val.get("questionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let turn_id = val
        .get("turnId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if cid.is_empty() || gid.is_empty() {
        return None;
    }
    let ordinal = val.get("ordinal").and_then(is_strict_int).unwrap_or(0);
    let blocking = val.get("blocking").and_then(Value::as_bool).unwrap_or(true);
    let question_text = val
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default_text = val
        .get("defaultText")
        .or_else(|| val.get("default"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at = val
        .get("createdAtMs")
        .and_then(is_strict_int)
        .or_else(|| val.get("createdAt").and_then(is_strict_int))
        .or_else(|| {
            val.get("createdAt")
                .and_then(|v| tofu_turn_lifecycle::commitments::due_ms(v).ok())
        })
        .unwrap_or(0)
        .max(0);
    let mut entry = Map::new();
    entry.insert("conversationId".to_owned(), Value::String(cid.to_owned()));
    entry.insert("turnId".to_owned(), Value::String(turn_id.to_owned()));
    entry.insert("ordinal".to_owned(), Value::from(ordinal));
    entry.insert("guidanceId".to_owned(), Value::String(gid.to_owned()));
    entry.insert("blocking".to_owned(), Value::Bool(blocking));
    entry.insert("question".to_owned(), Value::String(question_text));
    entry.insert("defaultText".to_owned(), Value::String(default_text));
    if let Some(rec) = val
        .get("recommendation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        entry.insert("recommendation".to_owned(), Value::String(rec.to_owned()));
    }
    if let Some(arr) = val.get("options").and_then(Value::as_array) {
        let opts: Vec<Value> = arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("label").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_owned()))
            })
            .collect();
        if !opts.is_empty() {
            entry.insert("options".to_owned(), Value::Array(opts));
        }
    }
    entry.insert("createdAt".to_owned(), Value::from(created_at));
    Some((cid.to_owned(), gid.to_owned(), Value::Object(entry)))
}

/// Load every active live `ask_human` question owned by `(owner, coordinator_id)`.
/// Returns `(entries, active_question_ids)` so callers can cross-check
/// `needs_owner_decision.questionId` against live questions deterministically.
pub(super) async fn load_coordinator_open_questions(
    routes: &NativeRoutes,
    owner: i64,
    coordinator_id: &str,
) -> (Vec<Value>, HashSet<String>) {
    if coordinator_id.is_empty() {
        return (Vec::new(), HashSet::new());
    }
    let prefix = format!("{owner}:");
    let Ok(rows) = super::super::router::list_namespace_records(
        routes,
        owner,
        super::super::router::QUESTIONS_NAMESPACE,
        &prefix,
    )
    .await
    else {
        return (Vec::new(), HashSet::new());
    };
    let mut entries = Vec::new();
    let mut ids = HashSet::new();
    for row in &rows {
        if let Some((cid, gid, entry)) = parse_open_question_record(owner, row) {
            if cid == coordinator_id {
                ids.insert(gid);
                entries.push(entry);
            }
        }
    }
    (entries, ids)
}

/// The available project-coordinator conversation for `owner`/`project_path`,
/// or `None` when the project is unbound. Single source for every "wake L1"
/// path: the dispatch service and the router both read this binding.
pub(crate) async fn coordinator_conversation_id(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
) -> Option<String> {
    let binding = read_coordination_binding(routes, owner, project_path)
        .await
        .ok()?;
    (binding.availability == "available" && !binding.conversation_id.is_empty())
        .then_some(binding.conversation_id)
}

pub(in crate::routes) async fn coordinator_turn_scope(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
    conversation_id: &str,
) -> Result<Option<Value>, ProjectRouteError> {
    let binding = read_coordination_binding(routes, owner, project_path).await?;
    Ok(
        (binding.availability == "available" && binding.conversation_id == conversation_id).then(
            || {
                json!({
                    "owner": owner,
                    "projectPath": binding.project_path,
                    "coordinatorId": binding.conversation_id,
                    "bindingRevision": binding.revision,
                })
            },
        ),
    )
}

pub(super) async fn read_coordination_binding(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<CoordinationBinding, ProjectRouteError> {
    let (project_path, key) = coordination_identity(owner, raw_path)?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(COORDINATION_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", payload).await?;
    if raw.is_null() {
        return Ok(CoordinationBinding {
            project_path,
            conversation_id: String::new(),
            revision: 0,
            availability: "unbound",
        });
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    let Some(val) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    if val.get("user_id").and_then(Value::as_i64) != Some(owner)
        || val.get("projectPath").and_then(Value::as_str) != Some(project_path.as_str())
    {
        return Err(integrity_err("Invalid coordination binding").into());
    }
    let Some(conv_id) = val.get("conversationId").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid coordination binding").into());
    };
    let Some(revision) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|version| *version > 0)
    else {
        return Err(integrity_err("Invalid coordination binding revision").into());
    };
    let availability = if conv_id.is_empty() {
        "unbound"
    } else {
        let available = match conversation_settings(routes, owner, conv_id).await? {
            Some(settings) => {
                let target_project = settings
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let archived = settings
                    .get("archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let read_only = settings
                    .get("readOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                normalize_project_path(target_project) == project_path && !archived && !read_only
            }
            None => false,
        };
        if available {
            "available"
        } else {
            "unavailable"
        }
    };
    Ok(CoordinationBinding {
        project_path,
        conversation_id: conv_id.to_owned(),
        revision,
        availability,
    })
}

/// Return the compaction scheduling reason and public protection label.
pub(in crate::routes) async fn project_compaction_protection(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
    conversation_id: &str,
) -> Result<Option<(&'static str, &'static str)>, ProjectRouteError> {
    let binding = read_coordination_binding(routes, owner, project_path).await?;
    if binding.conversation_id == conversation_id {
        Ok(Some((
            "coordinator_context_compaction_unsupported",
            "coordinator",
        )))
    } else if binding.revision > 0 {
        Ok(Some(("project_context_compaction_unsupported", "project")))
    } else {
        Ok(None)
    }
}

pub(super) async fn handle_coordination(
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
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordination_binding(routes, owner, &raw_path).await {
        Ok(binding) => {
            v4_conditional_read_response(method, headers, &binding.to_json(), request_id)
        }
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

pub(super) fn report_head_key(owner: i64, project: &str) -> String {
    // Matches `coordinator_reports`: `_digest(project)` hashes
    // `json.dumps(project, sort_keys=True, separators=(',', ':'), ensure_ascii=False)`.
    let encoded = serde_json::to_string(project).unwrap_or_else(|_| "\"\"".to_owned());
    format!("{owner}:{}", sha256_hex(encoded.as_bytes()))
}

pub(super) async fn handle_coordination_reports(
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
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordinator_reports(routes, owner, &raw_path).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

pub(super) async fn read_coordinator_reports(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<Value, ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "Project path is required".to_owned(),
        ));
    }
    let project = normalize_project_path(trimmed);
    let binding = read_coordination_binding(routes, owner, &project).await?;
    read_coordinator_report_view(routes, owner, &binding, true).await
}

pub(in crate::routes) async fn coordinator_report_metadata(
    routes: &NativeRoutes,
    owner: i64,
    binding: &super::super::router::CoordinationBinding,
) -> Result<Value, ProjectRouteError> {
    let binding = CoordinationBinding {
        project_path: binding.project_path.clone(),
        conversation_id: binding.conversation_id.clone(),
        revision: binding.revision,
        availability: binding.availability,
    };
    read_coordinator_report_view(routes, owner, &binding, false).await
}

/// Pipelined batch metadata read for Office facts: fetches all report heads in
/// one `query_many("record.get", ...)` round-trip and all referenced turn
/// headers in one `query_many("turn.get", ...)` round-trip without redundant
/// binding rechecks.
pub(in crate::routes) async fn coordinator_report_metadata_batch(
    routes: &NativeRoutes,
    owner: i64,
    bindings: &[super::super::router::CoordinationBinding],
) -> Vec<Result<Value, ProjectRouteError>> {
    if bindings.is_empty() {
        return Vec::new();
    }
    let mut head_indices = Vec::new();
    let mut head_payloads = Vec::new();
    for (idx, binding) in bindings.iter().enumerate() {
        if binding.availability == "available" {
            let mut hp = Map::new();
            hp.insert(
                "namespace".to_owned(),
                Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
            );
            hp.insert(
                "key".to_owned(),
                Value::String(report_head_key(owner, &binding.project_path)),
            );
            hp.insert("user_id".to_owned(), Value::from(owner));
            head_indices.push(idx);
            head_payloads.push(hp);
        }
    }
    let head_results = routes.query_many_results("record.get", head_payloads).await;

    let mut out: Vec<Option<Result<Value, ProjectRouteError>>> =
        (0..bindings.len()).map(|_| None).collect();
    for (idx, binding) in bindings.iter().enumerate() {
        if binding.availability != "available" {
            out[idx] = Some(Ok(empty_report_view(
                &binding.project_path,
                &binding.conversation_id,
                binding.revision,
            )));
        }
    }

    struct PendingTurn {
        idx: usize,
        pointer: Map<String, Value>,
        pointer_ordinal: i64,
        read_ordinal: i64,
        pointer_kind: String,
    }
    let mut pending_turns = Vec::new();
    let mut turn_payloads = Vec::new();

    for (idx, raw_res) in head_indices.into_iter().zip(head_results) {
        let binding = &bindings[idx];
        let raw = match raw_res {
            Ok(v) => v,
            Err(err) => {
                out[idx] = Some(Err(err.into()));
                continue;
            }
        };
        match parse_report_head_for_binding(
            owner,
            &binding.project_path,
            &binding.conversation_id,
            binding.revision,
            &raw,
        ) {
            Ok(None) => {
                out[idx] = Some(Ok(empty_report_view(
                    &binding.project_path,
                    &binding.conversation_id,
                    binding.revision,
                )));
            }
            Ok(Some(parsed)) => {
                let mut turn_payload = Map::new();
                turn_payload.insert(
                    "conversation_id".to_owned(),
                    Value::String(binding.conversation_id.clone()),
                );
                turn_payload.insert("turn_id".to_owned(), Value::String(parsed.turn_id));
                turn_payload.insert("user_id".to_owned(), Value::from(owner));
                turn_payload.insert("include_projection".to_owned(), Value::Bool(false));
                turn_payloads.push(turn_payload);
                pending_turns.push(PendingTurn {
                    idx,
                    pointer: parsed.pointer,
                    pointer_ordinal: parsed.pointer_ordinal,
                    read_ordinal: parsed.read_ordinal,
                    pointer_kind: parsed.pointer_kind,
                });
            }
            Err(err) => {
                out[idx] = Some(Err(err));
            }
        }
    }

    if !turn_payloads.is_empty() {
        let turn_results = routes.query_many_results("turn.get", turn_payloads).await;
        for (pending, turn_res) in pending_turns.into_iter().zip(turn_results) {
            let binding = &bindings[pending.idx];
            let turn_raw = match turn_res {
                Ok(val) => Some(val),
                Err(err) if err.code == "database_not_found" => None,
                Err(err) => {
                    out[pending.idx] = Some(Err(err.into()));
                    continue;
                }
            };
            out[pending.idx] = Some(finalize_report_view(
                &binding.project_path,
                &binding.conversation_id,
                binding.revision,
                pending.pointer,
                pending.pointer_ordinal,
                pending.read_ordinal,
                &pending.pointer_kind,
                turn_raw.as_ref(),
                false,
            ));
        }
    }

    out.into_iter()
        .enumerate()
        .map(|(idx, slot)| {
            slot.unwrap_or_else(|| {
                let b = &bindings[idx];
                Ok(empty_report_view(
                    &b.project_path,
                    &b.conversation_id,
                    b.revision,
                ))
            })
        })
        .collect()
}

struct ParsedReportHead {
    pointer: Map<String, Value>,
    pointer_ordinal: i64,
    read_ordinal: i64,
    turn_id: String,
    pointer_kind: String,
}

fn empty_report_view(project: &str, conversation_id: &str, revision: i64) -> Value {
    let mut result = Map::new();
    result.insert("projectPath".to_owned(), Value::String(project.to_owned()));
    result.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    result.insert("bindingRevision".to_owned(), Value::from(revision));
    result.insert("latest".to_owned(), Value::Null);
    result.insert("unread".to_owned(), Value::Bool(false));
    Value::Object(result)
}

fn parse_report_head_for_binding(
    owner: i64,
    project: &str,
    conversation_id: &str,
    revision: i64,
    raw: &Value,
) -> Result<Option<ParsedReportHead>, ProjectRouteError> {
    if raw.is_null() {
        return Ok(None);
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(_version) = row
        .get("version")
        .and_then(Value::as_i64)
        .filter(|v| *v >= 1)
    else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(head) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(scope) = head.get("scope").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    if scope.get("owner").and_then(Value::as_i64) != Some(owner)
        || scope.get("projectPath").and_then(Value::as_str) != Some(project)
    {
        return Err(integrity_err("Invalid Coordinator report record").into());
    }
    let Some(pointer) = head.get("latest").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(pointer_ordinal) = pointer.get("ordinal").and_then(Value::as_i64) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(read_ordinal) = head.get("readOrdinal").and_then(Value::as_i64) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    if read_ordinal > pointer_ordinal {
        return Err(integrity_err("Invalid Coordinator report record").into());
    }
    if scope.get("coordinatorId").and_then(Value::as_str) != Some(conversation_id)
        || scope.get("bindingRevision").and_then(Value::as_i64) != Some(revision)
    {
        return Ok(None);
    }
    let Some(turn_id) = pointer.get("turnId").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    let Some(pointer_kind) = pointer.get("kind").and_then(Value::as_str) else {
        return Err(integrity_err("Invalid Coordinator report record").into());
    };
    Ok(Some(ParsedReportHead {
        pointer: pointer.clone(),
        pointer_ordinal,
        read_ordinal,
        turn_id: turn_id.to_owned(),
        pointer_kind: pointer_kind.to_owned(),
    }))
}

#[allow(clippy::too_many_arguments)]
fn finalize_report_view(
    project: &str,
    conversation_id: &str,
    revision: i64,
    pointer: Map<String, Value>,
    pointer_ordinal: i64,
    read_ordinal: i64,
    pointer_kind: &str,
    turn_raw: Option<&Value>,
    include_content: bool,
) -> Result<Value, ProjectRouteError> {
    let mut result = match empty_report_view(project, conversation_id, revision) {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    let Some(turn) = turn_raw.and_then(Value::as_object) else {
        return Ok(Value::Object(result));
    };
    let expected_kind = format!("coordinator_report.{pointer_kind}");
    if turn.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || turn.get("ordinal").and_then(Value::as_i64) != Some(pointer_ordinal)
        || turn.get("kind").and_then(Value::as_str) != Some(expected_kind.as_str())
    {
        return Err(integrity_err("Coordinator report message is unavailable").into());
    }
    result.insert(
        "unread".to_owned(),
        Value::Bool(pointer_ordinal > read_ordinal),
    );
    let mut latest = pointer;
    if !include_content {
        result.insert("latest".to_owned(), Value::Object(latest));
        return Ok(Value::Object(result));
    }

    let projection = turn.get("projection").and_then(Value::as_object);
    let content = projection
        .and_then(|p| p.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    latest.insert("content".to_owned(), Value::String(content.to_owned()));

    let translated_raw = projection
        .and_then(|p| p.get("translatedContent"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let first_para = translated_raw.split("\n\n").next().unwrap_or("");
    let translated_norm: String = first_para.split_whitespace().collect::<Vec<_>>().join(" ");
    if !translated_norm.is_empty() {
        let clipped = if translated_norm.chars().count() <= REPORT_TRANSLATED_TITLE_MAX {
            translated_norm
        } else {
            let prefix: String = translated_norm
                .chars()
                .take(REPORT_TRANSLATED_TITLE_MAX - 1)
                .collect();
            format!("{prefix}\u{2026}")
        };
        latest.insert("translatedTitle".to_owned(), Value::String(clipped));
    }

    result.insert("latest".to_owned(), Value::Object(latest));
    Ok(Value::Object(result))
}

pub(in crate::routes) async fn coordinator_report_summary(
    routes: &NativeRoutes,
    owner: i64,
    binding: &super::super::router::CoordinationBinding,
) -> Result<Value, ProjectRouteError> {
    let report = coordinator_report_metadata(routes, owner, binding).await?;
    let latest = &report["latest"];
    if latest.is_null() {
        return Ok(Value::Null);
    }
    let title = latest["title"]
        .as_str()
        .ok_or_else(|| integrity_err("Invalid Coordinator report title"))?;
    let created_at = latest["createdAt"]
        .as_i64()
        .ok_or_else(|| integrity_err("Invalid Coordinator report creation time"))?;
    Ok(json!({
        "turnId":latest["turnId"],"kind":latest["kind"],"title":title,
        "createdAt":created_at,"unread":report["unread"],
    }))
}

async fn read_coordinator_report_view(
    routes: &NativeRoutes,
    owner: i64,
    binding: &CoordinationBinding,
    include_content: bool,
) -> Result<Value, ProjectRouteError> {
    let project = &binding.project_path;
    if binding.availability != "available" {
        return Ok(empty_report_view(
            project,
            &binding.conversation_id,
            binding.revision,
        ));
    }

    let mut head_payload = Map::new();
    head_payload.insert(
        "namespace".to_owned(),
        Value::String(REPORT_HEAD_NAMESPACE.to_owned()),
    );
    head_payload.insert(
        "key".to_owned(),
        Value::String(report_head_key(owner, project)),
    );
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", head_payload).await?;
    let Some(parsed) = parse_report_head_for_binding(
        owner,
        project,
        &binding.conversation_id,
        binding.revision,
        &raw,
    )?
    else {
        return Ok(empty_report_view(
            project,
            &binding.conversation_id,
            binding.revision,
        ));
    };

    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(binding.conversation_id.clone()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(parsed.turn_id));
    turn_payload.insert("user_id".to_owned(), Value::from(owner));
    if !include_content {
        turn_payload.insert("include_projection".to_owned(), Value::Bool(false));
    }
    let turn_raw = match routes.query("turn.get", turn_payload).await {
        Ok(val) => Some(val),
        Err(err) if err.code == "database_not_found" => None,
        Err(err) => return Err(err.into()),
    };

    finalize_report_view(
        project,
        &binding.conversation_id,
        binding.revision,
        parsed.pointer,
        parsed.pointer_ordinal,
        parsed.read_ordinal,
        &parsed.pointer_kind,
        turn_raw.as_ref(),
        include_content,
    )
}

pub(super) fn mailbox_key(owner: i64, project: &str, recipient: &str) -> String {
    tofu_turn_lifecycle::project_domain::mailbox_binding_key(owner, project, recipient)
}

fn is_valid_uuid_canonical(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

fn valid_project_message(msg: &Value) -> bool {
    let Some(m) = msg.as_object() else {
        return false;
    };
    let Some(id) = m.get("id").and_then(Value::as_str) else {
        return false;
    };
    let _ = id;
    if !matches!(
        m.get("state").and_then(Value::as_str),
        Some(
            "submitted"
                | "input_confirmed"
                | "acquired"
                | "delivered"
                | "rejected"
                | "deferred"
                | "superseded"
        )
    ) {
        return false;
    }
    let Some(content) = m.get("content").and_then(Value::as_str) else {
        return false;
    };
    if content.chars().count() > PROJECT_MESSAGES_MAX_CHARS {
        return false;
    }
    if !m.get("sender").is_some_and(Value::is_string)
        || !m.get("revision").and_then(Value::as_i64).is_some()
    {
        return false;
    }
    if !matches!(
        m.get("kind").and_then(Value::as_str),
        Some("reference" | "consult" | "report" | "question" | "assign" | "steer")
    ) {
        return false;
    }
    if let Some(dec) = m.get("decision").filter(|v| !v.is_null()) {
        if !matches!(
            dec.as_str(),
            Some(
                "accept"
                    | "reject"
                    | "defer"
                    | "supersede"
                    | "accepted"
                    | "rejected"
                    | "deferred"
                    | "conflict"
            )
        ) {
            return false;
        }
    }
    true
}

fn valid_message_list(msgs: &[Value]) -> bool {
    let mut seen = HashSet::new();
    for m in msgs {
        if !valid_project_message(m) {
            return false;
        }
        let id = m.get("id").and_then(Value::as_str).unwrap_or("");
        if !seen.insert(id) {
            return false;
        }
    }
    true
}

fn is_void_arrival(val: &Map<String, Value>) -> bool {
    val.len() == 1 && val.get("void").and_then(Value::as_bool) == Some(true)
}

fn build_mailbox_get_payload(
    key: &str,
    binding: &Value,
) -> Result<Map<String, Value>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PROJECT_MESSAGES_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key.to_owned()));
    let owner = binding["owner"]
        .as_i64()
        .ok_or_else(|| integrity_err("Invalid mailbox owner"))?;
    let project = binding["project"]
        .as_str()
        .ok_or_else(|| integrity_err("Invalid mailbox project"))?;
    let recipient = binding["recipient"]
        .as_str()
        .ok_or_else(|| integrity_err("Invalid mailbox recipient"))?;
    payload.insert("user_id".into(), json!(owner));
    payload.insert(
        "project_mailbox_binding".into(),
        json!(tofu_turn_lifecycle::project_domain::mailbox_binding_json(
            owner, project, recipient
        )),
    );
    Ok(payload)
}

fn parse_mailbox_get_raw(
    raw: Value,
) -> Result<(Option<Map<String, Value>>, i64), RouteStorageError> {
    if raw.is_null() {
        return Ok((None, 0));
    }
    let Some(row) = raw.as_object() else {
        return Err(integrity_err("Invalid project mailbox record"));
    };
    let Some(val) = row.get("value").and_then(Value::as_object) else {
        return Err(integrity_err("Invalid project mailbox record"));
    };
    let version = json_i64(row.get("version"));
    Ok((Some(val.clone()), version))
}

async fn mailbox_get(
    routes: &NativeRoutes,
    key: &str,
    binding: &Value,
) -> Result<(Option<Map<String, Value>>, i64), RouteStorageError> {
    let payload = build_mailbox_get_payload(key, binding)?;
    let raw = routes.query("record.get", payload).await?;
    parse_mailbox_get_raw(raw)
}

pub(super) struct MailboxHead {
    pub(super) messages: Vec<Value>,
    pub(super) sealed: usize,
    ticket_base: i64,
    tickets: i64,
    voided: Vec<i64>,
}

pub(super) async fn read_mailbox_head(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
) -> Result<MailboxHead, RouteStorageError> {
    let (raw_opt, _) = mailbox_get(routes, mkey, expected_binding).await?;
    let val = match raw_opt {
        Some(v) => v,
        None => {
            return Ok(MailboxHead {
                messages: Vec::new(),
                sealed: 0,
                ticket_base: 0,
                tickets: 0,
                voided: Vec::new(),
            });
        }
    };
    if val.get("binding") != Some(expected_binding) {
        return Err(integrity_err("Invalid project mailbox"));
    }

    let (messages, sealed, unlocated, ticket_base, tickets, voided, stalled) =
        if let Some(open_arr) = val.get("open").and_then(Value::as_array) {
            let sealed = val
                .get("sealed")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let unlocated = val
                .get("unlocated")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let ticket_base = val
                .get("ticketBase")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let tickets = val
                .get("tickets")
                .and_then(Value::as_i64)
                .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
            let voided: Option<Vec<i64>> = val
                .get("voided")
                .and_then(Value::as_array)
                .and_then(|arr| arr.iter().map(Value::as_i64).collect());
            let Some(voided) = voided else {
                return Err(integrity_err("Invalid project mailbox"));
            };
            let stalled = match val.get("stalled") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => Some(
                    n.as_i64()
                        .ok_or_else(|| integrity_err("Invalid project mailbox"))?,
                ),
                _ => return Err(integrity_err("Invalid project mailbox")),
            };
            (
                open_arr.clone(),
                sealed,
                unlocated,
                ticket_base,
                tickets,
                voided,
                stalled,
            )
        } else {
            let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
                return Err(integrity_err("Invalid project mailbox"));
            };
            let (sealed, unlocated) = if val.contains_key("sealed") {
                let s = val
                    .get("sealed")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
                let u = val
                    .get("unlocated")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| integrity_err("Invalid project mailbox"))?;
                (s, u)
            } else {
                (0i64, msgs.len() as i64)
            };
            let tickets = val.get("tickets").and_then(Value::as_i64).unwrap_or(0);
            let voided: Vec<i64> = match val.get("voided") {
                None => Vec::new(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .map(|x| {
                        x.as_i64()
                            .ok_or_else(|| integrity_err("Invalid project mailbox"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(integrity_err("Invalid project mailbox")),
            };
            let ticket_base = sealed * PROJECT_MESSAGES_PER_SEGMENT as i64 + msgs.len() as i64
                - tickets
                + voided.len() as i64;
            (
                msgs.clone(),
                sealed,
                unlocated,
                ticket_base,
                tickets,
                voided,
                None,
            )
        };

    if sealed < 0
        || ticket_base < 0
        || tickets < 0
        || messages.len() > PROJECT_MESSAGES_PER_SEGMENT
        || unlocated < 0
        || (unlocated as usize) > messages.len()
        || !valid_message_list(&messages)
    {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if voided.windows(2).any(|w| w[0] >= w[1]) || voided.iter().any(|&t| t < 1 || t > tickets) {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if stalled.is_some_and(|s| s != tickets + 1) {
        return Err(integrity_err("Invalid project mailbox"));
    }
    if sealed * PROJECT_MESSAGES_PER_SEGMENT as i64 + messages.len() as i64
        != ticket_base + tickets - voided.len() as i64
    {
        return Err(integrity_err("Invalid project mailbox"));
    }

    Ok(MailboxHead {
        messages,
        sealed: sealed as usize,
        ticket_base,
        tickets,
        voided,
    })
}

pub(super) async fn read_mailbox_segment(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
    number: usize,
) -> Result<Vec<Value>, RouteStorageError> {
    let seg_key = format!("{mkey}:segment:{number}");
    let (raw_opt, _) = mailbox_get(routes, &seg_key, expected_binding).await?;
    let Some(val) = raw_opt else {
        return Err(integrity_err("Invalid project mailbox segment"));
    };
    if val.get("binding") != Some(expected_binding)
        || val.get("segment").and_then(Value::as_i64) != Some(number as i64)
        || !val.get("sourceRevision").and_then(Value::as_i64).is_some()
    {
        return Err(integrity_err("Invalid project mailbox segment"));
    }
    let Some(msgs) = val.get("messages").and_then(Value::as_array) else {
        return Err(integrity_err("Invalid project mailbox segment"));
    };
    if msgs.len() != PROJECT_MESSAGES_PER_SEGMENT || !valid_message_list(msgs) {
        return Err(integrity_err("Invalid project mailbox segment"));
    }
    Ok(msgs.clone())
}

pub(super) async fn read_mailbox_tail(
    routes: &NativeRoutes,
    mkey: &str,
    binding: &Value,
    head: &MailboxHead,
) -> Result<Vec<Value>, RouteStorageError> {
    let (_, drawn) = mailbox_get(routes, &format!("{mkey}:tickets"), binding).await?;
    if drawn <= head.tickets {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    let mut seen: HashSet<String> = head
        .messages
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut payloads = Vec::with_capacity((drawn - head.tickets) as usize);
    for ticket in (head.tickets + 1)..=drawn {
        payloads.push(build_mailbox_get_payload(
            &format!("{mkey}:arrival:{ticket}"),
            binding,
        )?);
    }
    let raw_arrivals = routes.query_many("record.get", payloads).await?;
    for raw in raw_arrivals {
        let (arrival_opt, _) = parse_mailbox_get_raw(raw)?;
        let Some(arrival_map) = arrival_opt else {
            continue;
        };
        if is_void_arrival(&arrival_map) {
            continue;
        }
        let val = Value::Object(arrival_map);
        if !valid_project_message(&val) {
            return Err(integrity_err("Invalid project mailbox arrival"));
        }
        let id = val.get("id").and_then(Value::as_str).unwrap_or("");
        if seen.insert(id.to_owned()) {
            rows.push(val);
        }
    }
    Ok(rows)
}

pub(super) async fn locate_mailbox_message(
    routes: &NativeRoutes,
    mkey: &str,
    expected_binding: &Value,
    head: &MailboxHead,
    tail: &[Value],
    before_id: &str,
) -> Result<Option<usize>, RouteStorageError> {
    let base = head.sealed * PROJECT_MESSAGES_PER_SEGMENT;
    for (idx, m) in head.messages.iter().enumerate() {
        if m.get("id").and_then(Value::as_str) == Some(before_id) {
            return Ok(Some(base + idx));
        }
    }
    if !is_valid_uuid_canonical(before_id) {
        return Ok(None);
    }
    let (loc_opt, _) = mailbox_get(
        routes,
        &format!("{mkey}:message:{before_id}"),
        expected_binding,
    )
    .await?;
    let Some(loc) = loc_opt else {
        return Ok(None);
    };
    if loc.len() != 1 {
        return Err(integrity_err("Invalid project message locator"));
    }
    if let Some(seg_num) = loc.get("segment").and_then(Value::as_i64) {
        if seg_num < 0 {
            return Err(integrity_err("Invalid project message locator"));
        }
        let seg_idx = seg_num as usize;
        if seg_idx < head.sealed {
            let msgs = read_mailbox_segment(routes, mkey, expected_binding, seg_idx).await?;
            for (idx, m) in msgs.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(seg_idx * PROJECT_MESSAGES_PER_SEGMENT + idx));
                }
            }
        }
        return Ok(None);
    }
    if let Some(ticket) = loc.get("ticket").and_then(Value::as_i64) {
        if ticket < 1 {
            return Err(integrity_err("Invalid project message locator"));
        }
        if ticket > head.tickets {
            let start = base + head.messages.len();
            for (idx, m) in tail.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(start + idx));
                }
            }
            return Ok(None);
        }
        if head.voided.binary_search(&ticket).is_ok() {
            return Ok(None);
        }
        let voided_before = head.voided.partition_point(|&v| v < ticket) as i64;
        let position = head.ticket_base + ticket - 1 - voided_before;
        if position >= 0 && (position as usize) < base {
            let seg_idx = (position as usize) / PROJECT_MESSAGES_PER_SEGMENT;
            let msgs = read_mailbox_segment(routes, mkey, expected_binding, seg_idx).await?;
            for (idx, m) in msgs.iter().enumerate() {
                if m.get("id").and_then(Value::as_str) == Some(before_id) {
                    return Ok(Some(seg_idx * PROJECT_MESSAGES_PER_SEGMENT + idx));
                }
            }
        }
        return Ok(None);
    }
    Err(integrity_err("Invalid project message locator"))
}

pub(super) async fn handle_coordination_messages(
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
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let recipient = query_param(query, "conversation_id");
    let before_id = query_param(query, "before_id").unwrap_or_default();

    match read_project_messages(routes, owner, &raw_path, recipient.as_deref(), &before_id).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_project_messages(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
    recipient: Option<&str>,
    before_id: &str,
) -> Result<Value, ProjectRouteError> {
    let project = normalize_project_path(raw_path);
    let Some(conv_id) = recipient.filter(|s| !s.is_empty() && s.chars().count() <= 256) else {
        return Err(ProjectRouteError::BadRequest(
            "A bounded conversation ID is required".to_owned(),
        ));
    };
    let settings = match conversation_settings(routes, owner, conv_id).await? {
        Some(s) => s,
        None => {
            return Err(ProjectRouteError::BadRequest(
                "Conversation is unavailable for project communication".to_owned(),
            ));
        }
    };
    if settings
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || settings
            .get("readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Err(ProjectRouteError::BadRequest(
            "Conversation is unavailable for project communication".to_owned(),
        ));
    }
    let conv_project = normalize_project_path(
        settings
            .get("projectPath")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    if conv_project.is_empty() || (!project.is_empty() && conv_project != project) {
        return Err(ProjectRouteError::BadRequest(
            "Conversation is not in the authorized project".to_owned(),
        ));
    }

    let binding = json!({
        "owner": owner,
        "project": project,
        "recipient": conv_id,
    });
    let mkey = mailbox_key(owner, &project, conv_id);
    let head = read_mailbox_head(routes, &mkey, &binding).await?;
    let tail = read_mailbox_tail(routes, &mkey, &binding, &head).await?;

    let total = if !before_id.is_empty() {
        match locate_mailbox_message(routes, &mkey, &binding, &head, &tail, before_id).await? {
            Some(pos) => pos,
            None => {
                return Err(ProjectRouteError::BadRequest(
                    "Pagination ID is not in this scoped mailbox".to_owned(),
                ));
            }
        }
    } else {
        head.sealed * PROJECT_MESSAGES_PER_SEGMENT + head.messages.len() + tail.len()
    };

    let start = total.saturating_sub(PROJECT_MESSAGES_PAGE_SIZE);
    let sealed_end = head.sealed * PROJECT_MESSAGES_PER_SEGMENT;
    let mut rows: Vec<Value> = Vec::new();
    let mut pos = start;
    while pos < total.min(sealed_end) {
        let seg_num = pos / PROJECT_MESSAGES_PER_SEGMENT;
        let offset = pos % PROJECT_MESSAGES_PER_SEGMENT;
        let stop = total.min((seg_num + 1) * PROJECT_MESSAGES_PER_SEGMENT);
        let seg_msgs = read_mailbox_segment(routes, &mkey, &binding, seg_num).await?;
        let slice_end = stop - seg_num * PROJECT_MESSAGES_PER_SEGMENT;
        rows.extend_from_slice(&seg_msgs[offset..slice_end]);
        pos = stop;
    }
    if total > sealed_end {
        let combined: Vec<&Value> = head.messages.iter().chain(tail.iter()).collect();
        let slice_start = pos.max(sealed_end) - sealed_end;
        let slice_end = total - sealed_end;
        for item in &combined[slice_start..slice_end] {
            rows.push((*item).clone());
        }
    }

    let next_before_id = if total > rows.len() {
        rows.first()
            .and_then(|r| r.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let projected: Vec<Value> = rows
        .iter()
        .filter_map(Value::as_object)
        .map(|row| {
            let mut out = Map::new();
            for field in PROJECT_MESSAGE_VIEW_FIELDS {
                if let Some(val) = row.get(field) {
                    out.insert(field.to_owned(), val.clone());
                }
            }
            let content = row.get("content").and_then(Value::as_str).unwrap_or("");
            let truncated: String = content.chars().take(256).collect();
            out.insert("content".to_owned(), Value::String(truncated));
            Value::Object(out)
        })
        .collect();

    Ok(json!({
        "messages": projected,
        "next_before_id": next_before_id,
    }))
}

fn holder_consumption(holder: &Map<String, Value>) -> (i64, i64, bool) {
    let attempts = holder
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut observed = 0i64;
    let mut attempts_complete = true;
    for row in attempts {
        observed += json_i64(row.get("reported_tokens"));
        let phase_ok = matches!(
            row.get("phase").and_then(Value::as_str),
            Some("settled" | "voided")
        );
        let usage_ok = row
            .get("usage_complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !phase_ok || !usage_ok {
            attempts_complete = false;
        }
    }
    let summary = holder.get("settledModelUsage").and_then(Value::as_object);
    let summary_tokens = summary.map(|s| json_i64(s.get("tokens"))).unwrap_or(0);
    let summary_requests = summary.map(|s| json_i64(s.get("requests"))).unwrap_or(0);
    let summary_complete = summary
        .and_then(|s| s.get("complete"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    (
        observed + summary_tokens,
        attempts.len() as i64 + summary_requests,
        attempts_complete && summary_complete,
    )
}

async fn load_latest_budget_and_assignments(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
) -> Result<(Vec<Map<String, Value>>, Vec<Map<String, Value>>), RouteStorageError> {
    let mut head_payload = Map::new();
    head_payload.insert("user_id".to_owned(), Value::from(owner));
    head_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
    head_payload.insert("collection".to_owned(), Value::String("head".to_owned()));
    head_payload.insert("id".to_owned(), Value::String("root".to_owned()));

    let head_raw = routes.query("project.dispatch.get", head_payload).await?;
    let head_ready = head_raw.as_object().and_then(|row| {
        let val = row.get("value")?.as_object()?;
        if val.get("format").and_then(Value::as_str) != Some(DISPATCH_STORAGE_FORMAT)
            || val.get("owner").and_then(Value::as_i64) != Some(owner)
            || val.get("projectPath").and_then(Value::as_str) != Some(project)
        {
            return None;
        }
        let state = val.get("state")?.as_object()?;
        if state.get("format").and_then(Value::as_str) != Some(DISPATCH_CUTOVER_FORMAT) {
            return None;
        }
        Some(state.clone())
    });

    if let Some(state) = head_ready {
        if state.get("phase").and_then(Value::as_str) == Some("ready") {
            let Some(latest_id) = state
                .get("latestBudgetId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok((Vec::new(), Vec::new()));
            };
            let latest_id_hash = sha256_hex(latest_id.as_bytes());
            let mut req_payload = Map::new();
            req_payload.insert("user_id".to_owned(), Value::from(owner));
            req_payload.insert("project_path".to_owned(), Value::String(project.to_owned()));
            req_payload.insert(
                "collection".to_owned(),
                Value::String("requests".to_owned()),
            );
            req_payload.insert("id".to_owned(), Value::String(latest_id_hash.clone()));

            let prefix = format!("assignments:budget:{latest_id_hash}:");
            let req_fut = routes.query("project.dispatch.get", req_payload);
            let ids_fut = async {
                let mut assignment_ids: Vec<String> = Vec::new();
                let mut after_key = String::new();
                loop {
                    let mut list_payload = Map::new();
                    list_payload.insert("user_id".to_owned(), Value::from(owner));
                    list_payload
                        .insert("project_path".to_owned(), Value::String(project.to_owned()));
                    list_payload
                        .insert("collection".to_owned(), Value::String("indexes".to_owned()));
                    list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
                    list_payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
                    list_payload.insert("limit".to_owned(), Value::from(DISPATCH_PAGE_ROWS));
                    let page_raw = routes.query("project.dispatch.list", list_payload).await?;
                    let Some(entries) = page_raw.as_array() else {
                        return Err(integrity_err("Invalid dispatch page"));
                    };
                    if entries.is_empty() {
                        break;
                    }
                    for entry in entries {
                        let Some(k) = entry.get("key").and_then(Value::as_str) else {
                            return Err(integrity_err("Invalid dispatch page cursor"));
                        };
                        if !after_key.is_empty() && k <= after_key.as_str() {
                            return Err(integrity_err("Invalid dispatch page cursor"));
                        }
                        after_key = k.to_owned();
                        if let Some(aid) = entry
                            .get("value")
                            .and_then(Value::as_object)
                            .and_then(|v| v.get("id"))
                            .and_then(Value::as_str)
                        {
                            assignment_ids.push(aid.to_owned());
                        }
                    }
                    if (entries.len() as i64) < DISPATCH_PAGE_ROWS {
                        break;
                    }
                }
                Ok::<Vec<String>, RouteStorageError>(assignment_ids)
            };
            let (req_raw, assignment_ids) = tokio::try_join!(req_fut, ids_fut)?;
            let Some(budget) = req_raw
                .as_object()
                .and_then(|r| r.get("value"))
                .and_then(Value::as_object)
                .and_then(|v| v.get("record"))
                .and_then(Value::as_object)
                .cloned()
            else {
                return Err(integrity_err("Invalid dispatch request document"));
            };
            if budget.get("id").and_then(Value::as_str) != Some(latest_id) {
                return Err(integrity_err("Invalid dispatch request document"));
            }

            let payloads: Vec<Map<String, Value>> = assignment_ids
                .into_iter()
                .map(|aid| {
                    let mut get_payload = Map::new();
                    get_payload.insert("user_id".to_owned(), Value::from(owner));
                    get_payload
                        .insert("project_path".to_owned(), Value::String(project.to_owned()));
                    get_payload.insert(
                        "collection".to_owned(),
                        Value::String("assignments".to_owned()),
                    );
                    get_payload.insert("id".to_owned(), Value::String(sha256_hex(aid.as_bytes())));
                    get_payload
                })
                .collect();
            let assignments = if payloads.is_empty() {
                Vec::new()
            } else {
                routes
                    .query_many("project.dispatch.get", payloads)
                    .await?
                    .into_iter()
                    .filter_map(|doc_raw| {
                        doc_raw
                            .as_object()
                            .and_then(|d| d.get("value"))
                            .and_then(Value::as_object)
                            .and_then(|v| v.get("record"))
                            .and_then(Value::as_object)
                            .cloned()
                    })
                    .collect()
            };
            return Ok((vec![budget], assignments));
        }
    }

    // Legacy v1 (or mid-cutover frozen original) fallback.
    let legacy_key = format!("{owner}:{}", sha256_hex(project.as_bytes()));
    let mut legacy_payload = Map::new();
    legacy_payload.insert(
        "namespace".to_owned(),
        Value::String(DISPATCH_LEGACY_NAMESPACE.to_owned()),
    );
    legacy_payload.insert("key".to_owned(), Value::String(legacy_key));
    legacy_payload.insert("user_id".to_owned(), Value::from(owner));
    let raw = routes.query("record.get", legacy_payload).await?;
    if raw.is_null() {
        return Ok((Vec::new(), Vec::new()));
    }
    let Some(val) = raw
        .as_object()
        .and_then(|r| r.get("value"))
        .and_then(Value::as_object)
    else {
        return Err(integrity_err("Invalid dispatch record"));
    };
    let doc = if val.get("format").and_then(Value::as_str) == Some(DISPATCH_CUTOVER_FORMAT) {
        val.get("original").and_then(Value::as_object)
    } else {
        Some(val)
    };
    let Some(doc) = doc else {
        return Ok((Vec::new(), Vec::new()));
    };
    let budgets = doc
        .get("requestBudgets")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let assignments = doc
        .get("assignments")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    Ok((budgets, assignments))
}

pub(super) async fn handle_coordination_budget(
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
    let raw_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    match read_coordinator_budget(routes, owner, &raw_path).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => project_error_response(method, path, request_id, err),
    }
}

async fn read_coordinator_budget(
    routes: &NativeRoutes,
    owner: i64,
    raw_path: &str,
) -> Result<Value, ProjectRouteError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || raw_path.chars().count() > 4096 {
        return Err(ProjectRouteError::BadRequest(
            "A bounded project path is required".to_owned(),
        ));
    }
    let project = normalize_project_path(trimmed);
    if project.is_empty() {
        return Err(ProjectRouteError::BadRequest(
            "A canonical project is required".to_owned(),
        ));
    }
    let (budget_res, binding_res) = tokio::join!(
        load_latest_budget_and_assignments(routes, owner, &project),
        read_coordination_binding(routes, owner, &project),
    );
    let (budgets, assignments) = budget_res?;
    let binding = binding_res?;

    let latest = budgets
        .iter()
        .filter(|row| {
            row.get("coordinatorId").and_then(Value::as_str)
                == Some(binding.conversation_id.as_str())
                && row.get("bindingRevision").and_then(Value::as_i64) == Some(binding.revision)
        })
        .max_by_key(|row| json_i64(row.get("createdAt")));

    let Some(source) = latest else {
        return Ok(json!({
            "projectPath": project,
            "request": Value::Null,
        }));
    };

    let identity = source.get("id").and_then(Value::as_str).unwrap_or("");
    let (mut tokens, mut requests, mut complete) = holder_consumption(source);
    let mut tools: i64 = source
        .get("accounts")
        .and_then(Value::as_array)
        .map(|accs| accs.iter().map(|a| json_i64(a.get("toolCalls"))).sum())
        .unwrap_or(0);
    let mut active: i64 = 0;

    let mut attempt_ids: Vec<String> = Vec::new();
    let mut attempt_seen: HashSet<String> = HashSet::new();
    for row in &assignments {
        let budget_match = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("delegation"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("policy"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str)
            == Some(identity);
        if !budget_match {
            continue;
        }
        if let Some(aid) = row
            .get("execution")
            .and_then(Value::as_object)
            .and_then(|e| e.get("attemptId"))
            .and_then(Value::as_str)
        {
            if attempt_seen.insert(aid.to_owned()) {
                attempt_ids.push(aid.to_owned());
            }
        }
    }

    let mut attempt_cache: HashMap<String, Option<Map<String, Value>>> =
        HashMap::with_capacity(attempt_ids.len());
    if !attempt_ids.is_empty() {
        let payloads: Vec<Map<String, Value>> = attempt_ids
            .iter()
            .map(|aid| {
                let mut payload = Map::new();
                payload.insert("attempt_id".to_owned(), Value::String(aid.clone()));
                payload.insert("user_id".to_owned(), Value::from(owner));
                payload
            })
            .collect();
        if let Ok(results) = routes.query_many("turn.attempt.get", payloads).await {
            for (aid, val) in attempt_ids.into_iter().zip(results) {
                attempt_cache.insert(aid, val.as_object().cloned());
            }
        }
    }

    for row in &assignments {
        let budget_match = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("delegation"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("policy"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str)
            == Some(identity);
        if !budget_match {
            continue;
        }
        let (amount, count, known) = holder_consumption(row);
        tokens += amount;
        requests += count;
        if let Some(counter) = row.get("toolReservations").and_then(Value::as_object) {
            tools += json_i64(counter.get("count"));
        } else {
            let att_len = row
                .get("toolAttempts")
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
                .unwrap_or(0);
            let folded = row
                .get("settledToolUsage")
                .and_then(Value::as_object)
                .map(|s| json_i64(s.get("calls")))
                .unwrap_or(0);
            tools += att_len + folded;
        }
        complete = complete && known;

        let exec_attempt_id = row
            .get("execution")
            .and_then(Value::as_object)
            .and_then(|e| e.get("attemptId"))
            .and_then(Value::as_str);
        let terminal = if let Some(aid) = exec_attempt_id {
            attempt_cache
                .get(aid)
                .and_then(Option::as_ref)
                .is_some_and(|a| {
                    a.get("attemptId").and_then(Value::as_str) == Some(aid)
                        && a.get("status")
                            .and_then(Value::as_str)
                            .is_some_and(|s| TERMINAL_ATTEMPT_STATUSES.contains(&s))
                })
        } else {
            false
        };

        let revoked = row
            .get("grant")
            .and_then(Value::as_object)
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_coord = row
            .get("request")
            .and_then(Value::as_object)
            .and_then(|r| r.get("profile"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            == Some("coordinator");
        if !terminal && !revoked && !is_coord {
            active += 1;
        }
    }

    let source_turn_id = source
        .get("authorizationSource")
        .and_then(Value::as_object)
        .and_then(|a| a.get("turnId"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut view = Map::new();
    view.insert("id".to_owned(), Value::String(identity.to_owned()));
    view.insert(
        "sourceConversationId".to_owned(),
        source.get("coordinatorId").cloned().unwrap_or(Value::Null),
    );
    view.insert("sourceTurnId".to_owned(), source_turn_id);
    view.insert(
        "createdAt".to_owned(),
        source.get("createdAt").cloned().unwrap_or(Value::Null),
    );
    view.insert(
        "usage".to_owned(),
        json!({
            "tokens": tokens,
            "modelRequests": requests,
            "toolCalls": tools,
            "usageComplete": complete,
            "activeWorkers": active,
        }),
    );
    if let Some(pending) = source
        .get("pendingDecision")
        .filter(|v| !v.is_null() && v.as_object().is_none_or(|m| !m.is_empty()))
    {
        view.insert("pendingDecision".to_owned(), pending.clone());
    }

    Ok(json!({
        "projectPath": project,
        "request": Value::Object(view),
    }))
}
