//! Durable queue-row drain scope and legacy committed-attempt resolution.
//!
//! Every dequeue returns a persisted `rowInstanceId`. Rows written before that
//! identity existed receive a persisted `legacy:`-prefixed identity atomically
//! on first dequeue; only those rows may have a pre-upgrade
//! `turn.create_pair` attempt under the old `queue-drain:{queue_id}` command.
//! That old attempt is reused only when evidence proves it belongs to the
//! current row; an unprovable match preserves the row and reports explicitly.

use super::*;
use serde_json::{json, Map, Value};
use tofu_storage_client::StorageV2Client;

/// Scoped identity of the currently drained row.
pub(super) struct DrainingRowScope {
    pub(super) scope: String,
    pub(super) legacy: bool,
    pub(super) row_instance_id: Option<String>,
}

/// Stable command scope for one queue row. Pre-identity storage responses
/// (older authorities without `rowInstanceId`) keep the immutable-field digest
/// fallback and are treated as legacy.
pub(super) fn row_scope(item: &Value, conversation_id: &str) -> DrainingRowScope {
    if let Some(row_instance_id) = item
        .get("rowInstanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return DrainingRowScope {
            scope: tofu_contracts::queue_row_identity::drain_command_scope(row_instance_id),
            legacy: tofu_contracts::queue_row_identity::is_legacy_row_instance(row_instance_id),
            row_instance_id: Some(row_instance_id.to_owned()),
        };
    }
    let mut identity = json!({
        "ownerUserId": item.get("userId"),
        "conversationId": conversation_id,
        "queueId": item.get("queueId"),
        "timestamp": item.get("timestamp"),
        "kind": item.get("kind"),
        "priority": item.get("priority"),
        "payload": item.get("payload"),
        "config": item.get("config"),
    });
    identity.sort_all_objects();
    let digest = tofu_bytes_util::sha256_hex(&serde_json::to_vec(&identity).unwrap_or_default());
    DrainingRowScope {
        scope: format!("fallback:{}", &digest[..16]),
        legacy: true,
        row_instance_id: None,
    }
}

/// Authoritative drain `turn.create_pair` command ID for this row instance.
pub(super) fn scoped_drain_command_id(
    owner_user_id: u64,
    conversation_id: &str,
    queue_id: &str,
    row: &DrainingRowScope,
) -> String {
    match row.row_instance_id.as_deref() {
        Some(row_instance_id) => tofu_contracts::queue_row_identity::drain_command_id(
            owner_user_id,
            conversation_id,
            queue_id,
            row_instance_id,
        ),
        None => bounded_receipt_command_id(
            "queue-drain",
            owner_user_id,
            format!("queue-drain:{queue_id}:{}", row.scope),
            &[conversation_id, queue_id, row.scope.as_str()],
        ),
    }
}

/// Both authoritative drain command IDs for the legacy probe and the scoped
/// current-row command share the caller's one legacy command identity check.
pub(super) enum LegacyDrainResolution {
    /// No pre-upgrade attempt exists; create the scoped Turn for this row.
    NewScoped(String),
    /// Proven to be this row's committed pair; replay the legacy command.
    ReplayLegacy(String),
    /// Cannot prove ownership; preserve the row and report explicitly.
    Preserve(String),
}

fn normalized_projection(mut projection: Map<String, Value>) -> Value {
    projection.remove("timestamp");
    // Public Turn reads expose only wire-contract projection fields; storage
    // internal underscores (`_msgId`, `_isVirtualUser`, inbox markers) stay
    // private. Actor/kind are compared from the Turn row itself.
    projection.retain(|key, _| !key.starts_with('_'));
    let mut value = Value::Object(projection);
    value.sort_all_objects();
    value
}

fn input_projection_matches(
    stored: &Map<String, Value>,
    expected: &Map<String, Value>,
) -> (bool, bool) {
    let stored_content = stored.get("content").and_then(Value::as_str).unwrap_or("");
    let expected_content = expected
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let content_matches = stored_content == expected_content;
    let full = normalized_projection(stored.clone()) == normalized_projection(expected.clone());
    (full, content_matches)
}

fn probe_prior_legacy_finalize(
    client: &StorageV2Client,
    owner_user_id: u64,
    queue_id: &str,
) -> Result<bool, String> {
    let command_id = format!("queue-finalize:{queue_id}");
    if !tofu_bytes_util::command_id::is_valid_command_id(&command_id, max_receipt_command_bytes()) {
        // The old drain could not store an oversized receipt ID either.
        return Ok(false);
    }
    let probe = json!({
        "user_id": owner_user_id,
        "conv_id": "__tofu_queue_legacy_receipt_probe__",
        "queue_id": queue_id,
    });
    match client.command("queue.finalize", probe.as_object(), Some(&command_id), None) {
        Ok(_) => Ok(false),
        Err(error)
            if error.code == "database_conflict"
                && error.message.contains("command_id was reused") =>
        {
            Ok(true)
        }
        Err(error) => Err(format!("{}: {}", error.code, error.message)),
    }
}

fn max_receipt_command_bytes() -> usize {
    200
}

/// Resolve a pre-identity row's old committed attempt. Only a proven match is
/// replayed; unprovable evidence preserves the row and reports explicitly.
pub(super) fn resolve_legacy_drain(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    queue_id: &str,
    item: &Value,
    payload_obj: &Map<String, Value>,
    text: &str,
    kind: &str,
    is_human: bool,
    legacy_command_id: &str,
    scoped_command_id: &str,
) -> Result<LegacyDrainResolution, String> {
    let attempt = client
        .query(
            "turn.attempt.get",
            json!({
                "user_id": owner_user_id,
                "conversation_id": conversation_id,
                "command_id": legacy_command_id,
            })
            .as_object(),
            None,
            None,
        )
        .map_err(|error| {
            format!(
                "legacy attempt probe failed: {}: {}",
                error.code, error.message
            )
        })?;
    if attempt.is_null() {
        return Ok(LegacyDrainResolution::NewScoped(
            scoped_command_id.to_owned(),
        ));
    }
    if !attempt.is_object() {
        return Ok(LegacyDrainResolution::Preserve(format!(
            "legacy attempt lookup returned unexpected shape: {attempt}"
        )));
    }
    if probe_prior_legacy_finalize(client, owner_user_id, queue_id)? {
        // A previous legacy row with this deterministic queue ID finalized,
        // so the single legacy attempt predates the current row.
        return Ok(LegacyDrainResolution::NewScoped(
            scoped_command_id.to_owned(),
        ));
    }
    let Some(attempt_created_at) = attempt.get("createdAt").and_then(Value::as_i64) else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy attempt has no createdAt proof".into(),
        ));
    };
    let Some(output_turn_id) = attempt
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy attempt has no turnId".into(),
        ));
    };
    let turns = client
        .query(
            "turn.list",
            json!({
                "user_id": owner_user_id,
                "conversation_id": conversation_id,
                "lane_id": "main",
                "include_projection": true,
            })
            .as_object(),
            None,
            None,
        )
        .map_err(|error| {
            format!(
                "legacy turn projection read failed: {}: {}",
                error.code, error.message
            )
        })?;
    let Value::Array(turns) = turns else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy turn list returned unexpected shape".into(),
        ));
    };
    let Some(output) = turns.iter().find(|turn| {
        turn.get("turnId").and_then(Value::as_str) == Some(output_turn_id)
            && turn.get("actor").and_then(Value::as_str) == Some("assistant")
            && turn.get("kind").and_then(Value::as_str) == Some("reply")
    }) else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy attempt output turn is unavailable".into(),
        ));
    };
    let Some(output_ordinal) = output.get("ordinal").and_then(Value::as_i64) else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy output turn has no ordinal".into(),
        ));
    };
    let lane = output
        .get("laneId")
        .and_then(Value::as_str)
        .unwrap_or("main");
    let expected_actor = if is_human { "human" } else { "virtual_user" };
    let mut candidates = turns.iter().filter(|turn| {
        turn.get("laneId").and_then(Value::as_str).unwrap_or("main") == lane
            && turn.get("ordinal").and_then(Value::as_i64) == Some(output_ordinal - 1)
    });
    let Some(input_turn) = candidates.next() else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy submitted input turn is unavailable".into(),
        ));
    };
    if candidates.next().is_some() {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy submitted input turn is ambiguous".into(),
        ));
    }
    let input_actor = input_turn.get("actor").and_then(Value::as_str);
    let input_kind = input_turn.get("kind").and_then(Value::as_str);
    if input_actor != Some(expected_actor) || input_kind != Some("input") {
        return Ok(LegacyDrainResolution::NewScoped(
            scoped_command_id.to_owned(),
        ));
    }
    let Some(stored_projection) = input_turn.get("projection").and_then(Value::as_object) else {
        return Ok(LegacyDrainResolution::Preserve(
            "legacy submitted input turn has no projection".into(),
        ));
    };
    let row_created_at = item.get("timestamp").and_then(Value::as_i64);
    let placeholder = row_created_at.unwrap_or(1).max(1);
    let expected = queued_input_projection(
        payload_obj,
        text,
        kind,
        is_human,
        legacy_command_id,
        placeholder,
    );
    let (full_match, core_match) = input_projection_matches(stored_projection, &expected);
    if !full_match {
        if core_match {
            return Ok(LegacyDrainResolution::Preserve(
                "legacy submitted projection matches content but not immutable fields".into(),
            ));
        }
        return Ok(LegacyDrainResolution::NewScoped(
            scoped_command_id.to_owned(),
        ));
    }
    let Some(row_created_at) = row_created_at else {
        return Ok(LegacyDrainResolution::Preserve(
            "queue row has no timestamp for ownership proof".into(),
        ));
    };
    if attempt_created_at > row_created_at {
        return Ok(LegacyDrainResolution::ReplayLegacy(
            legacy_command_id.to_owned(),
        ));
    }
    if attempt_created_at < row_created_at {
        return Ok(LegacyDrainResolution::NewScoped(
            scoped_command_id.to_owned(),
        ));
    }
    Ok(LegacyDrainResolution::Preserve(format!(
        "legacy attempt createdAt={attempt_created_at} equals queue row timestamp={row_created_at}; ownership is unprovable"
    )))
}

/// Build the queued input projection exactly as drain has always sent it.
pub(super) fn queued_input_projection(
    payload_obj: &Map<String, Value>,
    text: &str,
    kind: &str,
    is_human: bool,
    command_id: &str,
    timestamp: i64,
) -> Map<String, Value> {
    let mut projection = payload_obj.clone();
    projection.insert("role".into(), json!("user"));
    projection.insert("content".into(), json!(text));
    projection.insert("timestamp".into(), json!(timestamp));
    projection.insert("_msgId".into(), json!(command_id));
    if !is_human {
        projection.insert("_isVirtualUser".into(), json!(true));
        if !projection.contains_key("origin") {
            projection.insert(
                "origin".into(),
                crate::engine::tools::coordination_runtime::canonical_nonhuman_origin(text, kind),
            );
        }
    }
    tofu_contracts::turn_steer::enforce_turn_projection_wire_contract(&mut projection);
    projection
}
