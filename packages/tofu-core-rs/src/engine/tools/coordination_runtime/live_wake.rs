//! Assistant output extraction, model resolution, and live turn enqueue/steer helpers.

use super::*;

pub(in crate::engine::tools) fn bounded_final_content(raw: &str) -> String {
    crate::engine::tool_output_budget::bound_summary_chars(raw, FINAL_ANSWER_SUMMARY_CHARS)
}

pub(in crate::engine::tools) fn extract_assistant_content_from_messages(
    messages: &[Value],
    turn_id: Option<&str>,
    attempt_id: &str,
) -> Option<String> {
    let target_attempt = (!attempt_id.is_empty()).then_some(attempt_id);
    let mut matched_target = false;
    if target_attempt.is_some() || turn_id.is_some() {
        for msg in messages.iter().rev() {
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let msg_attempt = msg
                .get("_attemptId")
                .or_else(|| msg.get("attemptId"))
                .or_else(|| msg.get("attempt_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let msg_turn = msg
                .get("_turnId")
                .or_else(|| msg.get("turnId"))
                .or_else(|| msg.get("turn_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let matches_attempt = target_attempt.is_some_and(|aid| msg_attempt == Some(aid));
            let matches_turn = turn_id.is_some_and(|tid| {
                msg_turn == Some(tid)
                    && target_attempt.is_none_or(|aid| msg_attempt.is_none_or(|ma| ma == aid))
            });
            if matches_attempt || matches_turn {
                matched_target = true;
                if let Some(content) = msg
                    .get("content")
                    .and_then(Value::as_str)
                    .map(bounded_final_content)
                    .filter(|s| !s.is_empty())
                {
                    return Some(content);
                }
            }
        }
        if matched_target {
            return None;
        }
    }
    messages.iter().rev().find_map(|msg| {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        msg.get("content")
            .and_then(Value::as_str)
            .map(bounded_final_content)
            .filter(|s| !s.is_empty())
    })
}

/// Read the bounded final assistant reply for a completed worker attempt without
/// failing reconciliation on storage errors and without passing `include_messages`.
pub(in crate::engine::tools) fn read_completed_attempt_final_content(
    client: &StorageV2Client,
    owner: u64,
    assignment_id: &str,
    conv_id: &str,
    turn_id: Option<&str>,
    attempt_id: &str,
) -> String {
    if conv_id.is_empty() {
        return String::new();
    }
    if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
        let payload = json!({
            "conversation_id": conv_id,
            "user_id": owner,
            "turn_id": tid,
            "include_projection": false,
            "content_preview_chars": FINAL_ANSWER_SUMMARY_CHARS,
        });
        match client.query("turn.get", payload.as_object(), None, None) {
            Ok(turn) if turn.is_object() => {
                let matches_attempt = attempt_id.is_empty()
                    || turn
                        .get("currentAttemptId")
                        .or_else(|| turn.get("current_attempt_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none_or(|cur| cur == attempt_id);
                if !matches_attempt {
                    return String::new();
                }
                let actor = turn.get("actor").and_then(Value::as_str).unwrap_or("");
                let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
                let proj_role = turn
                    .pointer("/projection/role")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_assistant = actor == "assistant"
                    || kind == "reply"
                    || proj_role == "assistant"
                    || (actor.is_empty() && kind.is_empty() && proj_role.is_empty());
                if !is_assistant {
                    return String::new();
                }
                match turn.get("contentPreview") {
                    Some(Value::String(preview)) => return bounded_final_content(preview),
                    Some(Value::Null) => return String::new(),
                    _ => {
                        if let Some(content) =
                            turn.pointer("/projection/content").and_then(Value::as_str)
                        {
                            return bounded_final_content(content);
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "reconcile_orphaned_delegated_workers: turn.get failed reading final content assignment={assignment_id} conv={conv_id} turn={tid}: {}",
                    err.diagnostic()
                );
            }
        }
    }
    match read_conversation_doc_window(client, owner, conv_id, DEFAULT_CONVERSATION_TAIL_MESSAGES) {
        Ok(doc) if doc.is_object() => doc
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|msgs| extract_assistant_content_from_messages(msgs, turn_id, attempt_id))
            .unwrap_or_default(),
        Ok(_) => String::new(),
        Err(err) => {
            eprintln!(
                "reconcile_orphaned_delegated_workers: conversation.get failed reading final content assignment={assignment_id} conv={conv_id}: {err}"
            );
            String::new()
        }
    }
}

pub(in crate::engine::tools) fn conversation_settings(doc: &Value) -> Option<&Map<String, Value>> {
    doc.get("settings")
        .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
        .and_then(Value::as_object)
}

pub(in crate::engine::tools) fn conversation_doc_id(doc: &Value) -> Option<&str> {
    doc.pointer("/metadata/id")
        .or_else(|| doc.get("id"))
        .or_else(|| doc.get("convId"))
        .or_else(|| doc.get("conversationId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// Resolve the Global Router relay destination for a Coordinator wake from the
/// live `project.coordination.binding.v1` record of the owner's router home.
/// Mirrors the front door's `coordinator_report_destination`: the router home
/// and Watchdog never relay to themselves, and an unavailable/rebound binding
/// yields no destination (the storage authority still resolves authoritatively).
pub(in crate::engine::tools) fn wake_router_report_destination(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    target_doc: Option<&Value>,
    data_root: Option<&Path>,
) -> Option<tofu_contracts::coordinator_report::ReportScope> {
    let root = data_root?;
    let home = router_home_path(root, owner);
    let watchdog = watchdog_home_path(root, owner);
    let source_norm = normalize_project_path(project_path);
    if owner == 0 || source_norm.is_empty() || source_norm == home || source_norm == watchdog {
        return None;
    }
    let row = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    )
    .ok()?;
    let version = row
        .get("version")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)?;
    let binding = row.get("value")?;
    let router_conv = binding
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    if target_doc
        .and_then(conversation_doc_id)
        .is_some_and(|target| target == router_conv)
    {
        return None;
    }
    let destination = tofu_contracts::coordinator_report::ReportScope {
        owner,
        project_path: home,
        coordinator_id: router_conv.to_owned(),
        binding_revision: version,
    };
    if !destination.matches_binding(binding, version) {
        return None;
    }
    let router_doc = read_conversation_doc(client, owner, router_conv, false).ok()?;
    let settings = router_doc
        .get("settings")
        .or_else(|| router_doc.pointer("/metadata/settings"))?;
    destination
        .matches_conversation_settings(settings)
        .then_some(destination)
}

pub(in crate::engine::tools) fn is_non_empty_setting(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        _ => true,
    }
}

/// Build the execution config for waking/steering a Coordinator or Router
/// conversation, preserving `preferredProviderId`, `modelRef`, `offeringId`,
/// `externalRuntime`, and `fallbackModel` while omitting empty/null values.
pub(in crate::engine::tools) fn build_wake_execution_config(
    client: &StorageV2Client,
    owner: u64,
    model: &str,
    role: &str,
    project_path: &str,
    target_doc: Option<&Value>,
    data_root: Option<&Path>,
) -> Map<String, Value> {
    let settings = target_doc.and_then(conversation_settings);
    let mut wake_cfg = Map::new();
    wake_cfg.insert("model".into(), json!(model));

    let fallback = settings
        .and_then(|s| {
            s.get("fallbackModel")
                .filter(|v| is_non_empty_setting(v))
                .or_else(|| s.get("fallback_model"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != model)
        .map(str::to_owned)
        .or_else(|| {
            let root = data_root?;
            let cfg_dir = if root.join("config").is_dir() {
                root.join("config")
            } else {
                root.to_path_buf()
            };
            let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
            let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
            (!fb.is_empty() && fb != model).then_some(fb)
        });
    if let Some(fb) = fallback {
        wake_cfg.insert("fallbackModel".into(), json!(fb));
    }

    if let Some(s) = settings {
        for (canonical, legacy) in [
            ("preferredProviderId", "preferred_provider_id"),
            ("offeringId", "offering_id"),
        ] {
            if let Some(val) = s
                .get(canonical)
                .filter(|v| is_non_empty_setting(v))
                .or_else(|| s.get(legacy))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                wake_cfg.insert(canonical.into(), json!(val));
            }
        }
        for (canonical, legacy) in [
            ("modelRef", "model_ref"),
            ("externalRuntime", "external_runtime"),
        ] {
            if let Some(val) = s
                .get(canonical)
                .filter(|v| is_non_empty_setting(v))
                .or_else(|| s.get(legacy).filter(|v| is_non_empty_setting(v)))
            {
                let normalized = match val {
                    Value::String(text) => json!(text.trim()),
                    other => other.clone(),
                };
                wake_cfg.insert(canonical.into(), normalized);
            }
        }
    }

    wake_cfg.insert("sessionRole".into(), json!(role));
    if !project_path.is_empty() {
        wake_cfg.insert("projectPath".into(), json!(project_path));
        wake_cfg.insert("workspace".into(), json!(project_path));
        if let Ok(binding_row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, project_path),
        ) {
            if let Some(rev) = binding_row.get("version").and_then(Value::as_u64) {
                wake_cfg.insert("coordinatorBindingRevision".into(), json!(rev));
            }
        }
        if let Some(destination) =
            wake_router_report_destination(client, owner, project_path, target_doc, data_root)
        {
            wake_cfg.insert(
                tofu_contracts::router_report_notice::ATTEMPT_DESTINATION.into(),
                json!(destination),
            );
        }
    }
    wake_cfg
}

/// Resolve a Worker's logical model under `docs/ROUTER.md` R5:
/// explicit role/tier Worker setting (`reviewerModel` / `fastWorkerModel` /
/// `workerModel`), else the lead's `modelOverride`, else its composer `model`,
/// else the Global Router's equivalent setting. Models cannot choose models.
pub(in crate::engine::tools) fn resolve_worker_model(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    role_label: &str,
    tier: &str,
    data_root: Option<&Path>,
) -> Option<String> {
    let extract = |doc: &Value, keys: &[&str]| -> Option<String> {
        let settings = doc
            .get("settings")
            .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
            .and_then(Value::as_object)?;
        for key in keys {
            if let Some(m) = settings
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_owned());
            }
        }
        None
    };
    let is_reviewer = role_label.eq_ignore_ascii_case("reviewer")
        || role_label.to_ascii_lowercase().contains("review");
    let is_fast = tier.eq_ignore_ascii_case("fast");
    let keys: &[&str] = if is_reviewer {
        &["reviewerModel", "workerModel", "modelOverride", "model"]
    } else if is_fast {
        &["fastWorkerModel", "workerModel", "modelOverride", "model"]
    } else {
        &["workerModel", "modelOverride", "model"]
    };
    if let Ok(doc) = read_conversation_doc(client, owner, parent_conv_id, false) {
        if let Some(m) = extract(&doc, keys) {
            return Some(m);
        }
    }
    if let Some(root) = data_root {
        let home = router_home_path(root, owner);
        if let Ok(row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_conv) = row["value"]["conversationId"].as_str() {
                if router_conv != parent_conv_id {
                    if let Ok(doc) = read_conversation_doc(client, owner, router_conv, false) {
                        if let Some(m) = extract(&doc, keys) {
                            return Some(m);
                        }
                    }
                }
            }
        }
    }
    None
}

pub(in crate::engine::tools) fn resolve_conversation_model(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    fallback_conv_id: Option<&str>,
    data_root: Option<&Path>,
) -> Option<String> {
    let extract = |doc: &Value, keys: &[&str]| -> Option<String> {
        let settings = doc
            .get("settings")
            .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
            .and_then(Value::as_object)?;
        for key in keys {
            if let Some(m) = settings
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_owned());
            }
        }
        None
    };
    if let Ok(doc) = read_conversation_doc(client, owner, conv_id, false) {
        if let Some(m) = extract(&doc, &["model"]) {
            return Some(m);
        }
    }
    if let Some(parent) = fallback_conv_id {
        if let Ok(doc) = read_conversation_doc(client, owner, parent, false) {
            if let Some(m) = extract(&doc, &["workerModel", "model"]) {
                return Some(m);
            }
        }
    }
    if let Some(root) = data_root {
        let home = router_home_path(root, owner);
        if let Ok(row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_conv) = row["value"]["conversationId"].as_str() {
                if let Ok(doc) = read_conversation_doc(client, owner, router_conv, false) {
                    if let Some(m) = extract(&doc, &["workerModel", "model"]) {
                        return Some(m);
                    }
                }
            }
        }
    }
    None
}

pub(in crate::engine::tools) fn is_turn_in_progress_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("turn_in_progress")
        || lower.contains("active attempt")
        || lower.contains("lane is busy")
}

pub(in crate::engine::tools) fn is_command_id_reused_error(err: &str) -> bool {
    err.contains("command_id was reused for a different request")
}

/// Derive a canonical `TurnOrigin` object for backend-injected nonhuman turns
/// so Lead/Watchdog/Worker wakes never fall back to missing origin (which the
/// UI previously rendered as an unattributed `Autopilot` user bubble).
pub(in crate::engine) fn canonical_nonhuman_origin(text: &str, queue_kind: &str) -> Value {
    let trimmed = text.trim_start();
    let initiator = if trimmed.starts_with("[Worker Settlement Notice") {
        "brain"
    } else if trimmed.starts_with("[Watchdog Stalled-Lead Resume]")
        || trimmed.starts_with("[Coordinator board revival]")
        || trimmed.starts_with("[Watchdog Scheduled Recheck]")
        || trimmed.starts_with("Scheduled Watchdog review:")
        || trimmed.starts_with("[Coordinator commitment due]")
        || trimmed.starts_with("[Restart outcome:")
        || trimmed.starts_with("[Quiet-hours release:")
        || trimmed.starts_with("Periodic Router Watchdog review")
    {
        "proactive"
    } else if trimmed.starts_with("[Watchdog Notice")
        || trimmed.starts_with("[Watchdog notice:")
        || trimmed.starts_with("[Watchdog fault signal:")
        || trimmed.starts_with("[Project report relay:")
        || trimmed.starts_with("[Coordinator report relay:")
        || trimmed.starts_with("[Project question relay:")
        || trimmed.starts_with("[Project message wake:")
        || trimmed.starts_with("[Conversation Watch Event:")
    {
        "peer"
    } else if queue_kind == "autopilot" {
        "autopilot"
    } else {
        "brain"
    };
    json!({
        "blockId": "origin",
        "initiator": initiator,
    })
}

/// Enqueue a live durable Turn + Worker job via `turn.create_pair`.
///
/// Always pairs `"dispatch_worker": true` with the contract's
/// `CONVERSATION_EXECUTOR_DISPATCH_MODE` (`turn.create_pair` refuses to
/// dispatch a Turn that states any other mode) and sets `"allowCreate": true`
/// on `conversation_defaults` when creating a new conversation.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn enqueue_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    input_actor: &str,
    config: Map<String, Value>,
    conversation_defaults: Option<Value>,
    custom_input_projection: Option<Value>,
    require_new_conversation: bool,
    require_lane_idle: bool,
    cmd_id: &str,
) -> Result<Value, String> {
    let now_ms = now_unix_ms();
    let mut payload = Map::new();
    payload.insert("conversation_id".into(), json!(conv_id));
    payload.insert("user_id".into(), json!(owner));
    payload.insert("command_id".into(), json!(cmd_id));
    payload.insert("lane_id".into(), json!("main"));
    payload.insert("output_actor".into(), json!("assistant"));
    payload.insert("kind".into(), json!("reply"));
    payload.insert("input_actor".into(), json!(input_actor));
    payload.insert("input_kind".into(), json!("input"));
    payload.insert("dispatch_worker".into(), json!(true));
    payload.insert(
        "dispatch_mode".into(),
        json!(tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE),
    );
    payload.insert(
        "require_new_conversation".into(),
        json!(require_new_conversation),
    );
    payload.insert("require_lane_idle".into(), json!(require_lane_idle));
    payload.insert("reject_if_human_queued".into(), json!(false));

    let mut projection = match custom_input_projection {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    projection
        .entry("role".to_owned())
        .or_insert_with(|| json!("user"));
    projection
        .entry("content".to_owned())
        .or_insert_with(|| json!(text));
    projection
        .entry("timestamp".to_owned())
        .or_insert_with(|| json!(now_ms));
    projection
        .entry("_msgId".to_owned())
        .or_insert_with(|| json!(cmd_id));
    if input_actor != "human" && !projection.contains_key("origin") {
        projection.insert("origin".to_owned(), canonical_nonhuman_origin(text, ""));
    }
    payload.insert("input_projection".into(), Value::Object(projection));

    let defaults = match (conversation_defaults, require_new_conversation) {
        (Some(Value::Object(mut obj)), true) => {
            obj.insert("allowCreate".into(), json!(true));
            Some(Value::Object(obj))
        }
        (Some(v), _) => Some(v),
        (None, true) => Some(json!({"allowCreate": true})),
        (None, false) => None,
    };
    if let Some(defaults) = defaults {
        payload.insert("conversation_defaults".into(), defaults);
    }
    payload.insert("config".into(), Value::Object(config));
    client
        .command("turn.create_pair", Some(&payload), Some(cmd_id), None)
        .map_err(|e| e.diagnostic())
}

pub(in crate::engine::tools) struct ActiveConversationAttempt {
    pub(in crate::engine::tools) attempt_id: String,
    pub(in crate::engine::tools) command_id: Option<String>,
}

/// The live Attempt occupying `conv_id`'s main lane. Candidate attempts come
/// from the visible active conversation job index, but each candidate's Turn
/// must authoritatively report `laneId == "main"`: a branch-lane attempt does
/// not make the main lane busy. Any failed identity read is an error so the
/// caller falls back to the original `turn.create_pair` contract path.
pub(in crate::engine::tools) fn main_lane_active_attempt(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
) -> Result<Option<ActiveConversationAttempt>, String> {
    let jobs = list_active_conversation_jobs(client, owner, Some(conv_id))?;
    for job in &jobs {
        let Some(attempt_id) = job_attempt_id(job) else {
            continue;
        };
        let attempt = client
            .query(
                "turn.attempt.get",
                json!({"user_id": owner, "attempt_id": attempt_id.as_str()}).as_object(),
                None,
                None,
            )
            .map_err(|error| error.diagnostic())?;
        if !matches!(
            attempt.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        ) {
            continue;
        }
        let turn_id = attempt
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|turn_id| !turn_id.is_empty())
            .ok_or_else(|| "active conversation attempt has no turnId".to_owned())?;
        let turn = client
            .query(
                "turn.get",
                json!({
                    "user_id": owner,
                    "conversation_id": conv_id,
                    "turn_id": turn_id,
                    "include_projection": false,
                    "content_preview_chars": 1,
                })
                .as_object(),
                None,
                None,
            )
            .map_err(|error| error.diagnostic())?;
        if turn.get("laneId").and_then(Value::as_str) != Some("main") {
            continue;
        }
        let command_id = attempt
            .get("commandId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Ok(Some(ActiveConversationAttempt {
            attempt_id,
            command_id,
        }));
    }
    Ok(None)
}

/// Whether `cmd_id` already owns a committed Attempt in `conv_id`, read
/// through the authority's attempt command index (`turn.attempt.get` accepts
/// `conversation_id` + `command_id`). A failed lookup is an error so callers
/// never shortcut past an unproven command identity.
pub(in crate::engine::tools) fn conversation_command_committed(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    cmd_id: &str,
) -> Result<bool, String> {
    let attempt = client
        .query(
            "turn.attempt.get",
            json!({
                "user_id": owner,
                "conversation_id": conv_id,
                "command_id": cmd_id,
            })
            .as_object(),
            None,
            None,
        )
        .map_err(|error| error.diagnostic())?;
    Ok(attempt.is_object())
}

#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn steer_active_attempt(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    attempt_id: &str,
    text: &str,
    input_actor: &str,
    custom_input_projection: Option<&Value>,
    queue_kind: &str,
    cmd_id: &str,
) -> Option<Value> {
    let images = custom_input_projection
        .and_then(|projection| projection.get("images"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let steer_cmd = format!("{cmd_id}:steer");
    let steer_origin = custom_input_projection
        .and_then(|projection| projection.get("origin"))
        .filter(|value| value.is_object())
        .cloned()
        .or_else(|| (input_actor != "human").then(|| canonical_nonhuman_origin(text, queue_kind)));
    let mut author_obj = Map::new();
    author_obj.insert("actor".into(), json!(input_actor));
    author_obj.insert("text".into(), json!(text));
    if let Some(origin) = steer_origin {
        author_obj.insert("origin".into(), origin);
    }
    let steer_payload = json!({
        "conversation_id": conv_id,
        "user_id": owner,
        "attempt_id": attempt_id,
        "command_id": steer_cmd,
        "text": text,
        "images": images,
        "author": Value::Object(author_obj),
    });
    match client.command(
        "turn.steer.commit",
        steer_payload.as_object(),
        Some(&steer_cmd),
        None,
    ) {
        Ok(steered) => Some(json!({
            "delivery": "steered",
            "attempt_id": attempt_id,
            "steer": steered,
        })),
        Err(err) if is_command_id_reused_error(&err.diagnostic()) => Some(json!({
            "delivery": "steered",
            "attempt_id": attempt_id,
            "replayed": true,
        })),
        Err(_) => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn queue_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    input_actor: &str,
    config: Map<String, Value>,
    custom_input_projection: Option<Value>,
    queue_kind: &str,
    cmd_id: &str,
) -> Result<Value, String> {
    let now_ms = now_unix_ms();
    let valid_kind = match queue_kind {
        "real" | "goal_continuation" | "peer_msg" | "workflow_step" | "autopilot"
        | "background_receipt" => queue_kind,
        _ if input_actor == "human" => "real",
        _ => "peer_msg",
    };
    let priority = match valid_kind {
        "real" => tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN,
        "peer_msg" => tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
        "background_receipt" => tofu_contracts::turn_steer::QUEUE_PRIORITY_BACKGROUND_RECEIPT,
        _ => tofu_contracts::turn_steer::QUEUE_PRIORITY_CONTINUATION,
    };
    let queue_id = format!("q:{}", &sha256_hex(cmd_id.as_bytes())[..20]);
    let mut msg = Map::new();
    msg.insert("text".into(), json!(text));
    msg.insert("input_actor".into(), json!(input_actor));
    msg.insert("timestamp".into(), json!(now_ms));
    let queue_origin = custom_input_projection
        .as_ref()
        .and_then(|p| p.get("origin"))
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| (input_actor != "human").then(|| canonical_nonhuman_origin(text, valid_kind)));
    if let Some(ref origin) = queue_origin {
        msg.insert("origin".into(), origin.clone());
        msg.insert(
            "author".into(),
            json!({
                "actor": input_actor,
                "text": text,
                "origin": origin,
            }),
        );
    }
    if let Some(mut proj) = custom_input_projection {
        if let (Some(obj), Some(origin)) = (proj.as_object_mut(), queue_origin.as_ref()) {
            obj.entry("origin".to_owned())
                .or_insert_with(|| origin.clone());
        }
        msg.insert("_user_msg".into(), proj);
    }
    let queue_payload = json!({
        "conv_id": conv_id,
        "user_id": owner,
        "queue_id": queue_id,
        "kind": valid_kind,
        "priority": priority,
        "message": Value::Object(msg),
        "config": Value::Object(config),
        "created_at_ms": now_ms,
    });
    let queued = client
        .command(
            "queue.enqueue",
            queue_payload.as_object(),
            Some(&queue_id),
            None,
        )
        .map_err(|e| e.diagnostic())?;
    Ok(json!({
        "delivery": "queued",
        "queue_id": queue_id,
        "queue": queued,
    }))
}

/// Enqueue a live turn on `conv_id`, and if the target lane is busy
/// (`turn_in_progress`), NEVER drop the wake/message: either steer the active
/// attempt via `turn.steer.commit` (when `prefer_steer` is true) or enqueue
/// durably via `queue.enqueue` so settlement drains it cleanly.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine::tools) fn enqueue_or_steer_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    input_actor: &str,
    config: Map<String, Value>,
    conversation_defaults: Option<Value>,
    custom_input_projection: Option<Value>,
    require_new_conversation: bool,
    prefer_steer: bool,
    queue_kind: &str,
    cmd_id: &str,
) -> Result<Value, String> {
    // A live main-lane Attempt for another command means `turn.create_pair`
    // can only refuse with `turn_in_progress`. Steer or queue from the
    // observed busy lane instead of issuing that guaranteed-refused write.
    // Never shortcut when this command already owns a committed Attempt (even
    // a settled one) or when the lane/command identity cannot be proven: both
    // fall through to `turn.create_pair` so its idempotent replay and conflict
    // contract stay authoritative.
    if let Ok(Some(active)) = main_lane_active_attempt(client, owner, conv_id) {
        let fresh_command = active.command_id.as_deref() != Some(cmd_id)
            && matches!(
                conversation_command_committed(client, owner, conv_id, cmd_id),
                Ok(false)
            );
        if fresh_command {
            if prefer_steer {
                if let Some(outcome) = steer_active_attempt(
                    client,
                    owner,
                    conv_id,
                    &active.attempt_id,
                    text,
                    input_actor,
                    custom_input_projection.as_ref(),
                    queue_kind,
                    cmd_id,
                ) {
                    return Ok(outcome);
                }
                // The active attempt may have just settled during the race window;
                // retry creating the live turn once before falling back to queue.
                match enqueue_live_turn(
                    client,
                    owner,
                    conv_id,
                    text,
                    input_actor,
                    config.clone(),
                    conversation_defaults.clone(),
                    custom_input_projection.clone(),
                    false,
                    true,
                    &format!("{cmd_id}:retry"),
                ) {
                    Ok(res) => {
                        return Ok(json!({
                            "delivery": "turn",
                            "turn": res.get("turn").cloned().unwrap_or(Value::Null),
                            "attempt": res.get("attempt").cloned().unwrap_or(Value::Null),
                            "raw": res,
                        }));
                    }
                    Err(err) if is_command_id_reused_error(&err) => {
                        return Ok(json!({
                            "delivery": "turn",
                            "replayed": true,
                        }));
                    }
                    Err(_) => {}
                }
            }
            return queue_live_turn(
                client,
                owner,
                conv_id,
                text,
                input_actor,
                config,
                custom_input_projection,
                queue_kind,
                cmd_id,
            );
        }
    }

    let first = enqueue_live_turn(
        client,
        owner,
        conv_id,
        text,
        input_actor,
        config.clone(),
        conversation_defaults.clone(),
        custom_input_projection.clone(),
        require_new_conversation,
        !require_new_conversation,
        cmd_id,
    );
    match first {
        Ok(res) => Ok(json!({
            "delivery": "turn",
            "turn": res.get("turn").cloned().unwrap_or(Value::Null),
            "attempt": res.get("attempt").cloned().unwrap_or(Value::Null),
            "raw": res,
        })),
        Err(err) if !is_turn_in_progress_error(&err) => Err(err),
        Err(_busy_err) => {
            if prefer_steer {
                if let Ok(Some(active)) = main_lane_active_attempt(client, owner, conv_id) {
                    if let Some(outcome) = steer_active_attempt(
                        client,
                        owner,
                        conv_id,
                        &active.attempt_id,
                        text,
                        input_actor,
                        custom_input_projection.as_ref(),
                        queue_kind,
                        cmd_id,
                    ) {
                        return Ok(outcome);
                    }
                    // The active attempt may have just settled during the race window;
                    // retry creating the live turn once before falling back to queue.
                    match enqueue_live_turn(
                        client,
                        owner,
                        conv_id,
                        text,
                        input_actor,
                        config.clone(),
                        conversation_defaults.clone(),
                        custom_input_projection.clone(),
                        false,
                        true,
                        &format!("{cmd_id}:retry"),
                    ) {
                        Ok(res) => {
                            return Ok(json!({
                                "delivery": "turn",
                                "turn": res.get("turn").cloned().unwrap_or(Value::Null),
                                "attempt": res.get("attempt").cloned().unwrap_or(Value::Null),
                                "raw": res,
                            }));
                        }
                        Err(err) if is_command_id_reused_error(&err) => {
                            return Ok(json!({
                                "delivery": "turn",
                                "replayed": true,
                            }));
                        }
                        Err(_) => {}
                    }
                }
            }
            queue_live_turn(
                client,
                owner,
                conv_id,
                text,
                input_actor,
                config,
                custom_input_projection,
                queue_kind,
                cmd_id,
            )
        }
    }
}

pub(in crate::engine::tools) fn run_git_bounded(
    program: &str,
    dir: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(program);
    cmd.arg("-C").arg(dir).args(args);
    let cancel = CancelToken::new();
    let deadline = Some(std::time::Instant::now() + timeout);
    crate::engine::tools::domain_cli::run_domain_command(&mut cmd, &cancel, deadline).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            format!("git timed out after {}ms", timeout.as_millis())
        } else {
            format!("git spawn failed: {e}")
        }
    })
}

pub(in crate::engine::tools) fn git_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = run_git_bounded(
        "git",
        dir,
        args,
        crate::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT,
    )?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

pub(in crate::engine::tools) fn is_git_repo(dir: &Path) -> bool {
    git_output(dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|s| s.eq_ignore_ascii_case("true"))
}

/// `git merge-base --is-ancestor` as a tri-state: `true`/`false` for the
/// verdict, `Err` when git itself could not answer (that must never read as
/// "not an ancestor" and silently pass a verification).
pub(in crate::engine::tools) fn git_is_ancestor(
    dir: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, String> {
    let out = run_git_bounded(
        "git",
        dir,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        crate::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT,
    )?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(format!(
                "git merge-base --is-ancestor {ancestor} {descendant} failed (exit {other:?}): \
                 {stderr}"
            ))
        }
    }
}

/// The `(project_path, branch)` a Coordinator asked to land, read off the
/// durable Worker assignment record. A missing field is an explicit error — the
/// accept path must never fall through to "accepted, nothing happened".
#[derive(Debug)]
pub(in crate::engine::tools) struct LandTargets {
    pub(in crate::engine::tools) project_path: String,
    pub(in crate::engine::tools) branch: String,
}

pub(in crate::engine::tools) fn land_targets(doc: &Value) -> Result<LandTargets, String> {
    let project_path = doc["project_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "assignment record has no `project_path`; nothing to land".to_owned())?;
    let branch = doc["branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("assignment record for {project_path} has no `branch`; nothing to land")
        })?;
    Ok(LandTargets {
        project_path: project_path.to_owned(),
        branch: branch.to_owned(),
    })
}

/// Canonical landing-queue owner for a Worker branch: the Worker conversation
/// that ran the assignment and recorded its checkpoint.
///
/// The authoritative assignment record stores `worker_conversation_id`;
/// records written before that field existed still resolve to the Worker
/// conversation derived from the assignment id, matching how
/// `delegate_project_work` creates Workers.
pub(in crate::engine::tools) fn worker_landing_owner(doc: &Value, assignment_id: &str) -> String {
    let recorded = doc["worker_conversation_id"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    if !recorded.is_empty() {
        return recorded.to_owned();
    }
    if assignment_id.is_empty() {
        "worker-landing".to_owned()
    } else {
        tofu_contracts::worker_assignment::worker_conversation_id(assignment_id)
    }
}

/// What a land attempt actually did. `landed` is the only field callers may
/// treat as "the work is on the project branch or integration ref now".
#[derive(Debug)]
pub(in crate::engine::tools) struct LandOutcome {
    pub(in crate::engine::tools) landed: bool,
    /// `true` when the branch tip is already an ancestor of `HEAD` (or the integration tip).
    pub(in crate::engine::tools) already_merged: bool,
    pub(in crate::engine::tools) landed_sha: Option<String>,
    pub(in crate::engine::tools) branch_tip: String,
    pub(in crate::engine::tools) base: String,
    /// Why nothing was landed; `None` only when `landed`.
    pub(in crate::engine::tools) reason: Option<String>,
    /// Human-readable note for the tool result (`Merged …` / `Landing skipped …`).
    pub(in crate::engine::tools) note: String,
    /// `"canonical"` when canonical checkout advanced, `"integration_ref"` when
    /// landed onto Layer 1 `refs/heads/tofu/integration/<slug>`, or `"none"`.
    pub(in crate::engine::tools) landed_tier: &'static str,
    pub(in crate::engine::tools) integration_ref: Option<String>,
    pub(in crate::engine::tools) canonical_synced: bool,
    pub(in crate::engine::tools) canonical_overlap_paths: Vec<String>,
}

/// A land attempt that must surface as `is_error: true`.
#[derive(Debug)]
pub(in crate::engine::tools) struct LandFailure {
    pub(in crate::engine::tools) error: &'static str,
    pub(in crate::engine::tools) detail: String,
    pub(in crate::engine::tools) branch_tip: Option<String>,
    pub(in crate::engine::tools) base: Option<String>,
}

/// True when a canonical checkout landing refusal/error is caused by dirty
/// local edits, target checkout write denial, stale CLI pin, or checkout lock
/// contention — conditions where Layer 1 zero-mutation integration-ref landing
/// succeeds cleanly without touching human working files.
pub(in crate::engine::tools) fn should_fallback_to_integration_ref(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("local edits overlap")
        || lower.contains("cannot-write-target-checkout")
        || lower.contains("cannot_write_target_checkout")
        || lower.contains("tool-stale")
        || lower.contains("an interrupted landing is pending")
        || lower.contains("has local edits")
        || lower.contains("acquired local edits")
        || lower.contains("workspace busy")
        || lower.contains("landing changes a file into a directory")
}
