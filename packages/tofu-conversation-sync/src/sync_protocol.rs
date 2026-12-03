//! Conversation-sync v3 protocol shaping, legacy read adapters, lineage
//! verification, and snapshot/turn-page/changes/heartbeat/reset envelope builders.
//! Ported from `lib/conversation_sync/service.py`.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::settings_policy::public_conversation_settings;
use crate::{encode_cursor, is_lineage_value, Position};

pub const ATTEMPT_EVIDENCE_REFERENCE_KEY: &str = "eventRef";
const LEGACY_LAST_ROUND_USAGE_FIELDS: &[&str] = &["subscriptionProvider", "accountId"];

/// Validate `provider_replay_payload` and `segment_payload` compatibility.
pub fn require_provider_replay_payload(
    value: &str,
    segment_payload: Option<&str>,
) -> Result<(), String> {
    if value != "full" && value != "none" {
        return Err("Invalid conversation provider replay payload".to_owned());
    }
    if value == "none" && !matches!(segment_payload, None | Some("refs")) {
        return Err("Provider replay omission requires reference segments".to_owned());
    }
    Ok(())
}

pub fn validate_snapshot_params(
    segment_payload: &str,
    tool_payload: &str,
    provider_replay_payload: &str,
    turn_limit: Option<i64>,
) -> Result<(), String> {
    if !matches!(tool_payload, "full" | "lazy")
        || (tool_payload == "lazy" && segment_payload != "refs")
    {
        return Err("Lazy tool payload requires reference segments".to_owned());
    }
    require_provider_replay_payload(provider_replay_payload, Some(segment_payload))?;
    if !matches!(segment_payload, "full" | "refs") {
        return Err("Invalid conversation segment payload".to_owned());
    }
    if let Some(limit) = turn_limit {
        if !(1..=256).contains(&limit) {
            return Err("Invalid conversation snapshot turn limit".to_owned());
        }
    }
    Ok(())
}

pub fn validate_turn_page_params(
    segment_payload: &str,
    tool_payload: &str,
    provider_replay_payload: &str,
) -> Result<(), String> {
    if !matches!(tool_payload, "full" | "lazy")
        || (tool_payload == "lazy" && segment_payload != "refs")
    {
        return Err("Lazy tool payload requires reference segments".to_owned());
    }
    require_provider_replay_payload(provider_replay_payload, Some(segment_payload))?;
    if !matches!(segment_payload, "full" | "refs") {
        return Err("Invalid conversation segment payload".to_owned());
    }
    Ok(())
}

/// Copy-on-write: strip diagnostic `event` / `eventRef` from an `attempt.event` change.
pub fn without_diagnostic_body(change: &Value, evidence_ref_key: &str) -> Value {
    let Some(obj) = change.as_object() else {
        return change.clone();
    };
    if obj.get("type").and_then(Value::as_str) != Some("attempt.event") {
        return change.clone();
    }
    let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
        return change.clone();
    };
    let Some(attempt_event) = payload.get("event").and_then(Value::as_object) else {
        return change.clone();
    };
    let Some(body) = attempt_event.get("payload").and_then(Value::as_object) else {
        return change.clone();
    };
    if !body.contains_key("event") && !body.contains_key(evidence_ref_key) {
        return change.clone();
    }
    let mut new_body = Map::with_capacity(body.len());
    for (k, v) in body {
        if k != "event" && k != evidence_ref_key {
            new_body.insert(k.clone(), v.clone());
        }
    }
    let mut new_attempt_event = attempt_event.clone();
    new_attempt_event.insert("payload".to_owned(), Value::Object(new_body));
    let mut new_payload = payload.clone();
    new_payload.insert("event".to_owned(), Value::Object(new_attempt_event));
    let mut new_change = obj.clone();
    new_change.insert("payload".to_owned(), Value::Object(new_payload));
    Value::Object(new_change)
}

/// Legacy read adapter 1: backfill missing `attemptId` on `clientObservations`.
pub fn backfill_legacy_observation_attempt_ids(turn: &Value) -> Value {
    let Some(turn_obj) = turn.as_object() else {
        return turn.clone();
    };
    let Some(proj) = turn_obj.get("projection").and_then(Value::as_object) else {
        return turn.clone();
    };
    let Some(trace) = proj.get("timingTrace").and_then(Value::as_object) else {
        return turn.clone();
    };
    let Some(obs) = trace.get("clientObservations").and_then(Value::as_array) else {
        return turn.clone();
    };
    let needs_patch = obs.iter().any(|item| {
        item.as_object()
            .is_some_and(|o| !o.contains_key("attemptId"))
    });
    if !needs_patch {
        return turn.clone();
    }
    let patched: Vec<Value> = obs
        .iter()
        .map(|item| match item.as_object() {
            Some(o) if !o.contains_key("attemptId") => {
                let mut m = o.clone();
                m.insert("attemptId".to_owned(), Value::String(String::new()));
                Value::Object(m)
            }
            _ => item.clone(),
        })
        .collect();
    let mut new_trace = trace.clone();
    new_trace.insert("clientObservations".to_owned(), Value::Array(patched));
    let mut new_proj = proj.clone();
    new_proj.insert("timingTrace".to_owned(), Value::Object(new_trace));
    let mut new_turn = turn_obj.clone();
    new_turn.insert("projection".to_owned(), Value::Object(new_proj));
    Value::Object(new_turn)
}

/// Legacy read adapter 2: drop leaked `subscriptionProvider` / `accountId` from `lastRoundUsage`.
pub fn drop_legacy_last_round_usage_attribution(turn: &Value) -> Value {
    let Some(turn_obj) = turn.as_object() else {
        return turn.clone();
    };
    let Some(proj) = turn_obj.get("projection").and_then(Value::as_object) else {
        return turn.clone();
    };
    let Some(last_round) = proj.get("lastRoundUsage").and_then(Value::as_object) else {
        return turn.clone();
    };
    let needs_patch = LEGACY_LAST_ROUND_USAGE_FIELDS
        .iter()
        .any(|k| last_round.contains_key(*k));
    if !needs_patch {
        return turn.clone();
    }
    let mut cleaned = Map::with_capacity(last_round.len());
    for (k, v) in last_round {
        if !LEGACY_LAST_ROUND_USAGE_FIELDS.contains(&k.as_str()) {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    let mut new_proj = proj.clone();
    new_proj.insert("lastRoundUsage".to_owned(), Value::Object(cleaned));
    let mut new_turn = turn_obj.clone();
    new_turn.insert("projection".to_owned(), Value::Object(new_proj));
    Value::Object(new_turn)
}

/// Run all registered persisted-read adapters in order over one stored turn.
pub fn adapt_turn_read(turn: &Value) -> Value {
    let t = backfill_legacy_observation_attempt_ids(turn);
    drop_legacy_last_round_usage_attribution(&t)
}

#[derive(Clone, Debug)]
pub struct LineageFields {
    pub epoch_field: String,
    pub head_digest_field: String,
    pub anchor_digest_field: String,
    pub change_digests_field: String,
    pub reset_without_lineage: String,
    pub reset_lineage_unproven: String,
    pub reset_change_replaced: String,
}

impl LineageFields {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let obj = v
            .as_object()
            .ok_or_else(|| "lineage config must be an object".to_owned())?;
        let get = |k: &str, d: &str| -> String {
            obj.get(k).and_then(Value::as_str).unwrap_or(d).to_owned()
        };
        Ok(Self {
            epoch_field: get("epochField", "authorityEpoch"),
            head_digest_field: get("headDigestField", "headDigest"),
            anchor_digest_field: get("anchorDigestField", "anchorDigest"),
            change_digests_field: get("changeDigestsField", "changeDigests"),
            reset_without_lineage: get("withoutLineage", "protocol_mismatch"),
            reset_lineage_unproven: get("lineageUnproven", "cursor_expired"),
            reset_change_replaced: get("changeReplaced", "cursor_invalid"),
        })
    }
}

/// Extract `(epoch, head_digest)` from a storage read, failing closed if missing/malformed.
pub fn extract_stored_lineage(
    stored: &Map<String, Value>,
    lineage: &LineageFields,
    operation: &str,
) -> Result<(String, String), String> {
    let epoch = stored
        .get(&lineage.epoch_field)
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_lineage_value(epoch) {
        return Err(format!("{operation} result carries no replay lineage"));
    }
    let head_digest = match stored.get(&lineage.head_digest_field) {
        None => return Err(format!("{operation} result carries no replay lineage")),
        Some(Value::Null) => String::new(),
        Some(Value::String(s)) if is_lineage_value(s) => s.clone(),
        _ => return Err(format!("{operation} result carries no replay lineage")),
    };
    Ok((epoch.to_owned(), head_digest))
}

/// Determine whether a replay position's lineage requires a reset at this read.
pub fn lineage_reset_reason(
    after: &Position,
    stored: &Map<String, Value>,
    epoch: &str,
    lineage: &LineageFields,
    operation: &str,
) -> Result<Option<String>, String> {
    if after.sequence != 0 && after.epoch.is_empty() {
        return Ok(Some(lineage.reset_without_lineage.clone()));
    }
    let reset_required = match stored.get("resetRequired") {
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|i| i != 0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    };
    if reset_required {
        let reason = stored
            .get("resetReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("cursor_invalid");
        return Ok(Some(reason.to_owned()));
    }
    if after.sequence == 0 {
        return Ok(None);
    }
    match stored.get(&lineage.anchor_digest_field) {
        None => Err(format!(
            "{operation} result does not name the cursor's change"
        )),
        Some(Value::Null) => {
            if after.epoch == epoch {
                Ok(None)
            } else {
                Ok(Some(lineage.reset_lineage_unproven.clone()))
            }
        }
        Some(Value::String(anchor)) if is_lineage_value(anchor) => {
            if anchor == &after.digest {
                Ok(None)
            } else {
                Ok(Some(lineage.reset_change_replaced.clone()))
            }
        }
        _ => Err(format!(
            "{operation} result does not name the cursor's change"
        )),
    }
}

/// Assemble the authoritative snapshot response envelope (pre-segment stabilization).
#[allow(clippy::too_many_arguments)]
pub fn assemble_snapshot_envelope(
    stored: &Map<String, Value>,
    conversation_id: &str,
    user_id: i64,
    server_boot_id: &str,
    heartbeat_interval_ms: i64,
    include_artifact_hint: bool,
    private_setting_keys: &BTreeSet<String>,
    lineage: &LineageFields,
) -> Result<Value, String> {
    let sequence = stored
        .get("syncSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let (epoch, head_digest) = extract_stored_lineage(stored, lineage, "turn.sync.snapshot")?;
    let user_str = user_id.to_string();
    let cursor = encode_cursor(
        conversation_id,
        &user_str,
        &Position {
            sequence,
            epoch,
            digest: head_digest,
        },
    )?;

    let raw_turns = stored
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut stored_turns = Vec::with_capacity(raw_turns.len());
    for mut raw_turn in raw_turns {
        if let Some(obj) = raw_turn.as_object_mut() {
            let needs_pres = obj
                .get("presentationId")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if needs_pres {
                let tid = obj
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                obj.insert("presentationId".to_owned(), Value::String(tid));
            }
        }
        stored_turns.push(adapt_turn_read(&raw_turn));
    }

    let settings = match stored.get("settings").and_then(Value::as_object) {
        Some(m) => public_conversation_settings(m, private_setting_keys),
        None => Map::new(),
    };

    let mut response = Map::new();
    response.insert("ok".to_owned(), Value::Bool(true));
    response.insert(
        "contract".to_owned(),
        Value::String("tofu.conversation-sync.snapshot/v1".to_owned()),
    );
    response.insert(
        "scope".to_owned(),
        json!({
            "kind": "conversation",
            "ownerId": user_id,
            "threadId": conversation_id,
        }),
    );
    response.insert(
        "conversationId".to_owned(),
        Value::String(conversation_id.to_owned()),
    );
    response.insert(
        "conversationRevision".to_owned(),
        Value::from(
            stored
                .get("conversationRevision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
    );
    response.insert("syncSeq".to_owned(), Value::from(sequence));
    response.insert("cursor".to_owned(), Value::String(cursor));
    response.insert(
        "serverBootId".to_owned(),
        Value::String(server_boot_id.to_owned()),
    );
    response.insert(
        "heartbeatIntervalMs".to_owned(),
        Value::from(heartbeat_interval_ms),
    );
    response.insert("settings".to_owned(), Value::Object(settings));
    response.insert("turns".to_owned(), Value::Array(stored_turns));
    response.insert(
        "attempts".to_owned(),
        Value::Array(
            stored
                .get("attempts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    response.insert(
        "queueItems".to_owned(),
        Value::Array(
            stored
                .get("queueItems")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    response.insert("pushWithheld".to_owned(), Value::Bool(false));

    if let Some(Value::Object(phase)) = stored.get("activeAttemptPhase") {
        response.insert(
            "activeAttemptPhase".to_owned(),
            Value::Object(phase.clone()),
        );
    }
    if let Some(Value::Object(window)) = stored.get("turnWindow") {
        response.insert("turnWindow".to_owned(), Value::Object(window.clone()));
    }
    if include_artifact_hint {
        if let Some(Value::Bool(has_artifacts)) = stored.get("hasArtifacts") {
            response.insert("hasArtifacts".to_owned(), Value::Bool(*has_artifacts));
        }
    }
    Ok(Value::Object(response))
}

/// Assemble a `ConversationTurnPage` envelope after verifying optional lineage.
#[allow(clippy::too_many_arguments)]
pub fn assemble_turn_page_envelope(
    stored: &Map<String, Value>,
    conversation_id: &str,
    user_id: i64,
    lane_id: &str,
    position: Option<&Position>,
    lineage: &LineageFields,
) -> Result<Value, (String, String)> {
    let sequence = stored
        .get("syncSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let (epoch, head_digest) = extract_stored_lineage(stored, lineage, "turn.sync.page")
        .map_err(|e| ("protocol_error".to_owned(), e))?;
    if let Some(pos) = position {
        if let Some(reason) = lineage_reset_reason(pos, stored, &epoch, lineage, "turn.sync.page")
            .map_err(|e| ("protocol_error".to_owned(), e))?
        {
            return Err(("stale".to_owned(), reason));
        }
    }
    let user_str = user_id.to_string();
    let cursor = encode_cursor(
        conversation_id,
        &user_str,
        &Position {
            sequence,
            epoch,
            digest: head_digest,
        },
    )
    .map_err(|e| ("value_error".to_owned(), e))?;

    let turns: Vec<Value> = stored
        .get("turns")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(adapt_turn_read).collect())
        .unwrap_or_default();

    let resolved_lane = stored
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(lane_id);

    Ok(json!({
        "ok": true,
        "contract": "tofu.conversation-sync.turn-page/v1",
        "conversationId": conversation_id,
        "conversationRevision": stored.get("conversationRevision").and_then(Value::as_i64).unwrap_or(0),
        "syncSeq": sequence,
        "cursor": cursor,
        "laneId": resolved_lane,
        "beforeOrdinal": stored.get("beforeOrdinal").and_then(Value::as_i64).unwrap_or(0),
        "nextBeforeOrdinal": stored.get("nextBeforeOrdinal").cloned().unwrap_or(Value::Null),
        "hasMore": stored.get("hasMore").is_some_and(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().is_some_and(|i| i != 0),
            _ => false,
        }),
        "totalTurns": stored.get("totalTurns").and_then(Value::as_i64).unwrap_or(0),
        "turns": turns,
        "attempts": stored.get("attempts").and_then(Value::as_array).cloned().unwrap_or_default(),
    }))
}

/// Process a `turn.sync.changes` storage response: lineage check, reset or
/// event cursor minting + diagnostic body stripping.
#[allow(clippy::too_many_arguments)]
pub fn process_changes_page(
    stored: &Map<String, Value>,
    conversation_id: &str,
    user_id: i64,
    after: &Position,
    diagnostic_payload: &str,
    evidence_ref_key: &str,
    lineage: &LineageFields,
) -> Result<Value, String> {
    let head = stored.get("head").and_then(Value::as_i64).unwrap_or(0);
    let (epoch, head_digest) = extract_stored_lineage(stored, lineage, "turn.sync.changes")?;
    let user_str = user_id.to_string();
    let head_cursor = encode_cursor(
        conversation_id,
        &user_str,
        &Position {
            sequence: head,
            epoch: epoch.clone(),
            digest: head_digest,
        },
    )?;

    if let Some(reason) = lineage_reset_reason(after, stored, &epoch, lineage, "turn.sync.changes")?
    {
        return Ok(json!({
            "kind": "reset",
            "head": head,
            "headCursor": head_cursor,
            "reason": reason,
            "resetFrame": build_reset_required_frame(conversation_id, &head_cursor, &reason),
        }));
    }

    let raw_events = stored
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(digests_val) = stored
        .get(&lineage.change_digests_field)
        .and_then(Value::as_array)
    else {
        return Err("turn.sync.changes result does not name each change's lineage".to_owned());
    };
    if digests_val.len() != raw_events.len() {
        return Err("turn.sync.changes result does not name each change's lineage".to_owned());
    }
    let mut digests = Vec::with_capacity(digests_val.len());
    for d in digests_val {
        let Some(s) = d.as_str() else {
            return Err("turn.sync.changes result does not name each change's lineage".to_owned());
        };
        if !is_lineage_value(s) {
            return Err("turn.sync.changes result does not name each change's lineage".to_owned());
        }
        digests.push(s.to_owned());
    }

    let mut positions = Vec::with_capacity(raw_events.len());
    let mut cursors = Vec::with_capacity(raw_events.len());
    for (event, digest) in raw_events.iter().zip(digests.iter()) {
        let seq = event
            .as_object()
            .and_then(|o| o.get("syncSeq"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let pos = Position {
            sequence: seq,
            epoch: epoch.clone(),
            digest: digest.clone(),
        };
        cursors.push(encode_cursor(conversation_id, &user_str, &pos)?);
        positions.push(pos);
    }

    let events: Vec<Value> = if diagnostic_payload == "none" {
        raw_events
            .iter()
            .map(|e| without_diagnostic_body(e, evidence_ref_key))
            .collect()
    } else {
        raw_events
    };

    let final_pos = if let Some(last) = positions.last() {
        last.clone()
    } else {
        let anchor_digest = stored
            .get(&lineage.anchor_digest_field)
            .and_then(Value::as_str)
            .filter(|s| is_lineage_value(s))
            .map(str::to_owned)
            .unwrap_or_else(|| after.digest.clone());
        Position {
            sequence: after.sequence,
            epoch: epoch.clone(),
            digest: anchor_digest,
        }
    };
    let final_cursor = encode_cursor(conversation_id, &user_str, &final_pos)?;

    Ok(json!({
        "kind": "events",
        "head": head,
        "events": events,
        "cursors": cursors,
        "position": {
            "sequence": final_pos.sequence,
            "epoch": final_pos.epoch,
            "digest": final_pos.digest,
        },
        "cursor": final_cursor,
        "headCursor": head_cursor,
        "hasMore": stored.get("hasMore").is_some_and(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().is_some_and(|i| i != 0),
            _ => false,
        }),
    }))
}

pub fn build_reset_required_frame(conversation_id: &str, cursor: &str, reason: &str) -> Value {
    json!({
        "contract": "tofu.conversation-sync.event/v1",
        "type": "sync.reset_required",
        "conversationId": conversation_id,
        "cursor": cursor,
        "reason": reason,
    })
}

pub fn build_heartbeat_frame(
    conversation_id: &str,
    cursor: &str,
    server_boot_id: &str,
    degraded: bool,
    push_withheld: bool,
) -> Value {
    json!({
        "contract": "tofu.conversation-sync.event/v1",
        "type": "sync.heartbeat",
        "conversationId": conversation_id,
        "cursor": cursor,
        "serverBootId": server_boot_id,
        "degraded": degraded,
        "pushWithheld": push_withheld,
    })
}

pub fn prepare_turn_read_envelope(stored: &Map<String, Value>) -> Value {
    let mut turn = Value::Object(stored.clone());
    if let Some(obj) = turn.as_object_mut() {
        let missing = obj
            .get("presentationId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
        if missing {
            let tid = obj
                .get("turnId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            obj.insert("presentationId".to_owned(), Value::String(tid));
        }
    }
    json!({
        "ok": true,
        "contract": "tofu.conversation-sync.turn-read/v1",
        "turn": adapt_turn_read(&turn),
    })
}

pub fn build_tool_effect_inspection_envelope(
    conversation_id: &str,
    turn_id: &str,
    operation_id: &str,
    outcome: &str,
    reason: &str,
) -> Value {
    json!({
        "ok": true,
        "contract": "tofu.conversation-sync.tool-effect-inspection/v1",
        "conversationId": conversation_id,
        "turnId": turn_id,
        "operationId": operation_id,
        "outcome": outcome,
        "reason": reason,
    })
}

/// Validate snapshot params and plan `project_representation_kwargs` for `ConversationSyncService.snapshot`.
pub fn plan_snapshot_read(
    segment_payload: &str,
    tool_payload: &str,
    provider_replay_payload: &str,
    turn_limit: Option<i64>,
    owner_cache_scope: Option<&str>,
) -> Result<Value, String> {
    validate_snapshot_params(
        segment_payload,
        tool_payload,
        provider_replay_payload,
        turn_limit,
    )?;
    let use_refs = segment_payload == "refs";
    let kwargs = if use_refs {
        let mut m = Map::new();
        if tool_payload == "lazy" {
            m.insert("lazy_tool_results".to_owned(), Value::Bool(true));
        }
        if provider_replay_payload == "none" {
            m.insert(
                "provider_replay".to_owned(),
                Value::String("none".to_owned()),
            );
        }
        if let Some(scope) = owner_cache_scope {
            m.insert(
                "owner_cache_scope".to_owned(),
                Value::String(scope.to_owned()),
            );
        }
        Value::Object(m)
    } else {
        Value::Null
    };
    Ok(json!({
        "useRefs": use_refs,
        "projectKwargs": kwargs,
    }))
}

/// Decide streaming-head read retry/staleness for `round_directory` and `turn_page`.
pub fn decide_head_read_retry(
    stored: &Map<String, Value>,
    expected_sync_sequence: i64,
    has_position: bool,
    is_round_directory: bool,
    attempt_index: usize,
    max_attempts: usize,
) -> Value {
    let stale = stored.get("stale") == Some(&Value::Bool(true));
    if !stale {
        return json!({"action": "done"});
    }
    let head_key = if is_round_directory {
        "syncSeq"
    } else {
        "syncSequence"
    };
    let head = stored.get(head_key).and_then(Value::as_i64).unwrap_or(0);
    if is_round_directory {
        if head < expected_sync_sequence || attempt_index + 1 >= max_attempts {
            json!({"action": "done"})
        } else {
            json!({"action": "retry", "nextSequence": head})
        }
    } else if head < expected_sync_sequence {
        if has_position {
            json!({"action": "stale", "syncSequence": Value::Null, "reason": "cursor_invalid"})
        } else {
            json!({"action": "stale", "syncSequence": head, "reason": Value::Null})
        }
    } else if attempt_index + 1 >= max_attempts {
        json!({"action": "stale", "syncSequence": head, "reason": Value::Null})
    } else {
        json!({"action": "retry", "nextSequence": head})
    }
}

/// Validate `_SharedSnapshotAuthority.representation` request parameters.
pub fn validate_snapshot_view_request(
    name: &str,
    has_projector: bool,
    has_kwargs: bool,
) -> Result<bool, String> {
    if name == "full" {
        if has_projector || has_kwargs {
            return Err("The full snapshot representation is authoritative".to_owned());
        }
        return Ok(true);
    }
    if name.is_empty() || !has_projector {
        return Err("A derived snapshot representation requires a projector".to_owned());
    }
    Ok(false)
}

/// Validate `changes` payload parameters in one call.
pub fn validate_changes_params(
    diagnostic_payload: &str,
    provider_replay_payload: &str,
) -> Result<(), String> {
    if diagnostic_payload != "full" && diagnostic_payload != "none" {
        return Err("Invalid conversation diagnostic payload".to_owned());
    }
    require_provider_replay_payload(provider_replay_payload, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_adapters_lift_legacy_shapes_without_mutating() {
        let turn = json!({
            "turnId": "t1",
            "projection": {
                "timingTrace": {
                    "clientObservations": [{"kind": "paint"}, {"kind": "done", "attemptId": "a1"}]
                },
                "lastRoundUsage": {
                    "inputTokens": 10,
                    "subscriptionProvider": "anthropic",
                    "accountId": "acc-1"
                }
            }
        });
        let adapted = adapt_turn_read(&turn);
        assert_eq!(
            adapted["projection"]["timingTrace"]["clientObservations"][0]["attemptId"],
            ""
        );
        assert_eq!(
            adapted["projection"]["timingTrace"]["clientObservations"][1]["attemptId"],
            "a1"
        );
        assert!(adapted["projection"]["lastRoundUsage"]
            .get("subscriptionProvider")
            .is_none());
        assert!(adapted["projection"]["lastRoundUsage"]
            .get("accountId")
            .is_none());
        assert_eq!(adapted["projection"]["lastRoundUsage"]["inputTokens"], 10);
    }

    #[test]
    fn without_diagnostic_body_strips_only_event_and_ref() {
        let change = json!({
            "type": "attempt.event",
            "payload": {
                "event": {
                    "payload": {
                        "event": {"huge": 1},
                        "eventRef": {"taskId": "t", "sequence": 1},
                        "phase": "thinking"
                    }
                }
            }
        });
        let stripped = without_diagnostic_body(&change, "eventRef");
        let body = stripped["payload"]["event"]["payload"].as_object().unwrap();
        assert!(!body.contains_key("event"));
        assert!(!body.contains_key("eventRef"));
        assert_eq!(body.get("phase"), Some(&json!("thinking")));
    }

    #[test]
    fn prepare_turn_read_fills_default_presentation_id() {
        let env = prepare_turn_read_envelope(
            json!({"turnId": "t-42", "projection": {}})
                .as_object()
                .unwrap(),
        );
        assert_eq!(env["contract"], "tofu.conversation-sync.turn-read/v1");
        assert_eq!(env["turn"]["presentationId"], "t-42");
    }

    #[test]
    fn snapshot_plan_head_retry_and_view_validation_work() {
        let plan = plan_snapshot_read("refs", "lazy", "none", Some(10), Some("scope1")).unwrap();
        assert_eq!(plan["useRefs"], true);
        assert_eq!(plan["projectKwargs"]["lazy_tool_results"], true);
        assert_eq!(plan["projectKwargs"]["provider_replay"], "none");
        assert_eq!(plan["projectKwargs"]["owner_cache_scope"], "scope1");

        let retry = decide_head_read_retry(
            json!({"stale": true, "syncSequence": 9})
                .as_object()
                .unwrap(),
            5,
            true,
            false,
            0,
            4,
        );
        assert_eq!(retry["action"], "retry");
        assert_eq!(retry["nextSequence"], 9);

        let stale = decide_head_read_retry(
            json!({"stale": true, "syncSequence": 3})
                .as_object()
                .unwrap(),
            5,
            true,
            false,
            0,
            4,
        );
        assert_eq!(stale["action"], "stale");
        assert_eq!(stale["reason"], "cursor_invalid");

        assert!(validate_snapshot_view_request("full", false, false).unwrap());
        assert!(validate_snapshot_view_request("full", true, false).is_err());
        assert!(!validate_snapshot_view_request("refs", true, false).unwrap());
        assert!(validate_changes_params("bad", "full").is_err());
    }
}
