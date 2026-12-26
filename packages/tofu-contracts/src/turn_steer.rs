//! Preserve committed steer records across ordinary Worker projection replacement.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

const COMMITTED_STEER_RECORDS: &str = "_userSteerInjects";
pub const BLOCK_PREFIX: &str = "injection:user-steer:";
/// Older executors only consume `BLOCK_PREFIX` and must skip unhydrated reports.
pub const REPORT_BLOCK_PREFIX: &str = "injection:router-report:";
/// Stored steer records carry at most this much preview text.
pub const PREVIEW_CHARS: usize = 1200;

/// Canonical ascending durable-queue priorities (`ORDER BY priority, position, id`;
/// smaller numeric value executes first). Human owner input always preempts
/// synthetic coordinator wakes, peer relays, and background continuations.
pub const QUEUE_PRIORITY_HUMAN_STEER_FALLBACK: u64 = 10;
pub const QUEUE_PRIORITY_HUMAN: u64 = 20;
pub const QUEUE_PRIORITY_PEER_OR_WAKE: u64 = 60;
pub const QUEUE_PRIORITY_BACKGROUND_RECEIPT: u64 = 80;
pub const QUEUE_PRIORITY_CONTINUATION: u64 = 100;

/// Declared `ConversationSyncV3_TurnOrigin.initiator` vocabulary (`contracts/api_v1.yaml`).
pub const VALID_ORIGIN_INITIATORS: [&str; 9] = [
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];

/// Declared properties of `ConversationSyncV3_TurnOrigin` (`contracts/conversation_sync_v3.yaml`).
pub const VALID_ORIGIN_FIELDS: [&str; 10] = [
    "blockId",
    "initiator",
    "sourceConversationId",
    "peerHuman",
    "brain",
    "autopilotRunId",
    "boardTaskId",
    "scheduledTaskId",
    "channel",
    "forwardedFrom",
];

/// Declared properties of `ConversationSyncV3_TurnForwardedFrom`
/// (`contracts/conversation_sync_v3.yaml`).
pub const ORIGIN_FORWARDED_FIELDS: [&str; 7] = [
    "conversationId",
    "turnId",
    "steerId",
    "instructionId",
    "questionId",
    "question",
    "excerpt",
];

/// Declared `ConversationSyncV3_TurnActor` vocabulary (`contracts/api_v1.yaml`).
pub const VALID_TURN_ACTORS: [&str; 5] =
    ["human", "assistant", "planner", "critic", "virtual_user"];

/// Declared top-level properties of `ConversationSyncV3_TurnProjection` (`contracts/api_v1.yaml`),
/// sorted lexicographically for `binary_search` and contract-tested against `contracts/api_v1.yaml`.
pub const VALID_PROJECTION_KEYS: [&str; 100] = [
    "_autopilotRunId",
    "_bgCommandInjects",
    "_boardTaskId",
    "_brainDispatch",
    "_brainEpic",
    "_branchLanes",
    "_compactionArchiveId",
    "_compactions",
    "_ctx",
    "_estimatedPromptTokens",
    "_flowApproved",
    "_flowIteration",
    "_flowNextPhase",
    "_flowNodeId",
    "_flowPlannerIteration",
    "_flowRunId",
    "_foldedToolRounds",
    "_fromConv",
    "_inboxInjects",
    "_initiator",
    "_isCompactionSummary",
    "_isFlowPlanner",
    "_isFlowReview",
    "_isStuck",
    "_isVirtualUser",
    "_peerHuman",
    "_peerInjects",
    "_peerMessage",
    "_proactive",
    "_proactiveTaskId",
    "_showingTranslation",
    "_stallNudges",
    "_swarmAutoContinue",
    "_timer",
    "_translateDone",
    "_translateError",
    "_translateFailed",
    "_translateModel",
    "_translatePartial",
    "_translatePartialByRound",
    "_translateSkippedReason",
    "_translateStatus",
    "_translateStatusKind",
    "_translateTaskId",
    "_userSteerInjects",
    "activityTimeline",
    "apiRounds",
    "attachments",
    "backgroundCommand",
    "boardTaskId",
    "compaction",
    "content",
    "contextSnapshot",
    "controlOutcome",
    "convRefs",
    "cost",
    "error",
    "evidenceLedger",
    "fallbackFrom",
    "fallbackKind",
    "fallbackModel",
    "fallbackReason",
    "fileChanges",
    "imageGeneration",
    "images",
    "lastRoundUsage",
    "model",
    "modifiedFileList",
    "modifiedFiles",
    "modifiedFilesTruncated",
    "orchestration",
    "origin",
    "originalContent",
    "pdfTexts",
    "planExecution",
    "preset",
    "proposedPlan",
    "provenance",
    "providerId",
    "provider_id",
    "replyQuotes",
    "rolledBack",
    "routeSnapshot",
    "segments",
    "sessionBoundary",
    "thinking",
    "thinkingDepth",
    "timestamp",
    "timingTrace",
    "todoState",
    "toolRounds",
    "translatedContent",
    "translation",
    "turnIntent",
    "usage",
    "usageComplete",
    "usageRecovery",
    "videos",
    "waitingOn",
    "wakeEvent",
];

/// Return whether `key` is a declared top-level property of `ConversationSyncV3_TurnProjection`.
pub fn is_valid_projection_key(key: &str) -> bool {
    VALID_PROJECTION_KEYS.binary_search(&key).is_ok()
}

/// Contract string bounds on `ConversationSyncV3_TurnToolRejection` (`contracts/api_v1.yaml`).
pub const TOOL_REJECTION_KIND_MAX_CHARS: usize = 128;
pub const TOOL_REJECTION_ATTEMPTED_MAX_CHARS: usize = 256;
pub const TOOL_REJECTION_TOOL_MAX_CHARS: usize = 256;
pub const TOOL_REJECTION_REASON_MAX_CHARS: usize = 4096;
pub const TOOL_REJECTION_SUGGESTIONS_MAX_ITEMS: usize = 16;
pub const TOOL_REJECTION_SUGGESTION_MAX_CHARS: usize = 256;

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_owned()
    } else {
        value.chars().take(max_chars).collect()
    }
}

/// Map a raw `origin.initiator` string into the declared `TurnOrigin.initiator` enum.
pub fn normalize_origin_initiator(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    for declared in VALID_ORIGIN_INITIATORS {
        if trimmed == declared {
            return declared;
        }
    }
    "proactive"
}

/// Ensure a `TurnOrigin` object retains only declared `VALID_ORIGIN_FIELDS`
/// properties and carries a non-empty `blockId` and a declared `initiator`.
pub fn normalize_origin_object(origin: &mut Map<String, Value>) {
    origin.retain(|key, _| VALID_ORIGIN_FIELDS.contains(&key.as_str()));
    if origin
        .get("blockId")
        .and_then(Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        origin.insert("blockId".to_owned(), Value::String("origin".to_owned()));
    }
    let normalized = origin
        .get("initiator")
        .and_then(Value::as_str)
        .map(normalize_origin_initiator)
        .unwrap_or("proactive");
    origin.insert("initiator".to_owned(), Value::String(normalized.to_owned()));
}

/// Normalize a `ConversationSyncV3_TurnSteerAuthor` object in place.
/// Returns `false` when neither `author.text` nor `fallback_text` yields a
/// non-empty string (caller should omit the optional `author` field rather than
/// emit a contract violation).
pub fn normalize_steer_author(author: &mut Value, fallback_text: &str) -> bool {
    let Some(map) = author.as_object_mut() else {
        return false;
    };
    map.retain(|key, _| matches!(key.as_str(), "actor" | "origin" | "text"));
    let actor = map
        .get("actor")
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|raw| VALID_TURN_ACTORS.iter().copied().find(|&v| v == raw))
        .unwrap_or("virtual_user");
    map.insert("actor".to_owned(), Value::String(actor.to_owned()));
    let has_text = map
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty());
    if !has_text {
        if fallback_text.is_empty() {
            return false;
        }
        map.insert("text".to_owned(), Value::String(fallback_text.to_owned()));
    }
    match map.get_mut("origin") {
        Some(Value::Object(origin)) => normalize_origin_object(origin),
        Some(_) => {
            map.remove("origin");
        }
        None => {}
    }
    true
}

/// Enforce `ConversationSyncV3_TurnToolRejection` string/list bounds in place.
pub fn normalize_tool_rejection_map(rejection: &mut Map<String, Value>) {
    let kind = rejection
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| truncate_chars(value, TOOL_REJECTION_KIND_MAX_CHARS))
        .unwrap_or_else(|| "tool_rejected".to_owned());
    rejection.insert("kind".to_owned(), Value::String(kind));
    for (field, limit) in [
        ("attempted", TOOL_REJECTION_ATTEMPTED_MAX_CHARS),
        ("tool", TOOL_REJECTION_TOOL_MAX_CHARS),
        ("reason", TOOL_REJECTION_REASON_MAX_CHARS),
    ] {
        if let Some(Value::String(text)) = rejection.get_mut(field) {
            if text.chars().count() > limit {
                *text = truncate_chars(text, limit);
            }
        }
    }
    if let Some(Value::Array(items)) = rejection.get_mut("suggestions") {
        items.truncate(TOOL_REJECTION_SUGGESTIONS_MAX_ITEMS);
        for item in items.iter_mut() {
            if let Value::String(text) = item {
                if text.chars().count() > TOOL_REJECTION_SUGGESTION_MAX_CHARS {
                    *text = truncate_chars(text, TOOL_REJECTION_SUGGESTION_MAX_CHARS);
                }
            }
        }
    }
}

fn normalize_tool_rejection_fields(container: &mut Map<String, Value>) {
    for key in ["_rejected", "rejected", "rejection"] {
        if let Some(Value::Object(rejection)) = container.get_mut(key) {
            normalize_tool_rejection_map(rejection);
        }
    }
}

fn normalize_tool_round_rejections(round_obj: &mut Map<String, Value>) {
    normalize_tool_rejection_fields(round_obj);
    if let Some(Value::Object(result)) = round_obj.get_mut("result") {
        normalize_tool_rejection_fields(result);
    }
    if let Some(Value::Array(results)) = round_obj.get_mut("results") {
        for item in results.iter_mut() {
            if let Some(result_obj) = item.as_object_mut() {
                normalize_tool_rejection_fields(result_obj);
            }
        }
    }
}

fn normalize_injection_record(record: &mut Value) {
    let Some(map) = record.as_object_mut() else {
        return;
    };
    let preview_fallback = map
        .get("previews")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|first| first.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let keep_author = match map.get_mut("author") {
        Some(author) => normalize_steer_author(author, &preview_fallback),
        None => true,
    };
    if !keep_author {
        map.remove("author");
    }
}

/// Normalize a Turn `projection` map for storage/wire hygiene: folds `text`,
/// `author.origin`, and `initiator`, strips leaked queue-envelope fields
/// (`_steerFallback`, `input_actor`, `_requeuedFromSteer`), coerces
/// `origin.initiator` to declared vocabulary, backfills/validates steer
/// `author.text`, and bounds `TurnToolRejection` strings.
///
/// Storage authorities (`tofu-db`) call this so internal tracking fields such as
/// `_deviceWaitId` remain intact in storage; HTTP/SSE wire boundaries call
/// [`enforce_turn_projection_wire_contract`] to enforce the strict OpenAPI
/// `ConversationSyncV3_TurnProjection` property whitelist.
pub fn normalize_projection_wire_hygiene(projection: &mut Map<String, Value>) {
    // 1. Fold/strip undeclared `text` (preserving into `content` if `content` is absent/empty).
    if let Some(raw_text) = projection.remove("text") {
        let missing_content = projection
            .get("content")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
        if missing_content {
            if let Value::String(text) = raw_text {
                if !text.is_empty() {
                    projection.insert("content".to_owned(), Value::String(text));
                }
            }
        }
    }
    // 2. Fold/strip undeclared top-level `author` (keeping its `origin` if projection has none).
    if let Some(raw_author) = projection.remove("author") {
        if !projection.contains_key("origin") {
            if let Some(Value::Object(origin)) = raw_author
                .as_object()
                .and_then(|author| author.get("origin"))
            {
                projection.insert("origin".to_owned(), Value::Object(origin.clone()));
            }
        }
    }
    // 3. Strip known leaked queue-envelope markers and fold legacy top-level `initiator`.
    projection.remove("_steerFallback");
    projection.remove("input_actor");
    projection.remove("_requeuedFromSteer");
    if let Some(raw_initiator) = projection.remove("initiator") {
        if !projection.contains_key("origin") {
            if let Some(raw) = raw_initiator.as_str().filter(|s| !s.trim().is_empty()) {
                projection.insert(
                    "origin".to_owned(),
                    json!({
                        "blockId": "origin",
                        "initiator": normalize_origin_initiator(raw),
                    }),
                );
            }
        }
    }
    // 4. Normalize `origin` object when present.
    match projection.get_mut("origin") {
        Some(Value::Object(origin)) => normalize_origin_object(origin),
        Some(_) => {
            projection.remove("origin");
        }
        None => {}
    }
    // 5. Normalize injection lanes (`_userSteerInjects`, etc.) so `author.text` and
    //    `author.origin.initiator` always satisfy `ConversationSyncV3_TurnSteerAuthor`.
    for lane in [
        COMMITTED_STEER_RECORDS,
        "_inboxInjects",
        "_peerInjects",
        "_bgCommandInjects",
        "_stallNudges",
    ] {
        if let Some(Value::Array(records)) = projection.get_mut(lane) {
            for record in records.iter_mut() {
                normalize_injection_record(record);
            }
        }
    }
    // 6. Bound tool rejections in `toolRounds` and `segments`.
    if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
        for round in rounds.iter_mut() {
            if let Some(round_obj) = round.as_object_mut() {
                normalize_tool_round_rejections(round_obj);
            }
        }
    }
    if let Some(Value::Array(segments)) = projection.get_mut("segments") {
        for segment in segments.iter_mut() {
            if let Some(seg_obj) = segment.as_object_mut() {
                normalize_tool_round_rejections(seg_obj);
                if let Some(Value::Object(embedded_round)) = seg_obj.get_mut("_round") {
                    normalize_tool_round_rejections(embedded_round);
                }
            }
        }
    }
}

/// Normalize a Turn `projection` map AND enforce the closed OpenAPI
/// `ConversationSyncV3_TurnProjection` property whitelist (`VALID_PROJECTION_KEYS`)
/// so no undeclared storage-internal or queue-envelope field ever reaches wire clients.
pub fn enforce_turn_projection_wire_contract(projection: &mut Map<String, Value>) {
    normalize_projection_wire_hygiene(projection);
    projection.retain(|key, _| is_valid_projection_key(key));
}

/// Apply wire hygiene AND the closed `ConversationSyncV3_TurnProjection`
/// whitelist to a `projectionPatch` operation list.
pub fn normalize_patch_wire_hygiene(patch: &mut Value) {
    let Some(ops) = patch
        .as_object_mut()
        .and_then(|map| map.get_mut("operations"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    ops.retain_mut(|operation| {
        let Some(op_obj) = operation.as_object_mut() else {
            return true;
        };
        let path: Vec<String> = op_obj
            .get("path")
            .and_then(Value::as_array)
            .map(|segments| {
                segments
                    .iter()
                    .map(|seg| {
                        seg.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| seg.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        if path.is_empty() {
            if let Some(Value::Object(projection)) = op_obj.get_mut("value") {
                enforce_turn_projection_wire_contract(projection);
            }
            return true;
        }
        if !is_valid_projection_key(path[0].as_str()) {
            return false;
        }
        match path[0].as_str() {
            "origin" => {
                if path.len() == 1 {
                    if let Some(Value::Object(origin)) = op_obj.get_mut("value") {
                        normalize_origin_object(origin);
                    }
                } else if path.len() >= 2 && !VALID_ORIGIN_FIELDS.contains(&path[1].as_str()) {
                    return false;
                } else if path.len() == 2 && path[1] == "initiator" {
                    if let Some(Value::String(raw)) = op_obj.get_mut("value") {
                        *raw = normalize_origin_initiator(raw).to_owned();
                    }
                }
            }
            "_userSteerInjects" | "_inboxInjects" | "_peerInjects" | "_bgCommandInjects"
            | "_stallNudges" => {
                if path.len() == 1 {
                    if let Some(Value::Array(records)) = op_obj.get_mut("value") {
                        for record in records.iter_mut() {
                            normalize_injection_record(record);
                        }
                    }
                } else if path.len() == 2 {
                    if let Some(record) = op_obj.get_mut("value") {
                        normalize_injection_record(record);
                    }
                }
            }
            "toolRounds" | "segments" => {
                if path.len() == 1 {
                    if let Some(Value::Array(items)) = op_obj.get_mut("value") {
                        for item in items.iter_mut() {
                            if let Some(obj) = item.as_object_mut() {
                                normalize_tool_round_rejections(obj);
                                if let Some(Value::Object(embedded)) = obj.get_mut("_round") {
                                    normalize_tool_round_rejections(embedded);
                                }
                            }
                        }
                    }
                } else if path.len() == 2 {
                    if let Some(Value::Object(obj)) = op_obj.get_mut("value") {
                        normalize_tool_round_rejections(obj);
                        if let Some(Value::Object(embedded)) = obj.get_mut("_round") {
                            normalize_tool_round_rejections(embedded);
                        }
                    }
                } else if path.last().is_some_and(|tail| {
                    matches!(tail.as_str(), "_rejected" | "rejected" | "rejection")
                }) {
                    if let Some(Value::Object(rejection)) = op_obj.get_mut("value") {
                        normalize_tool_rejection_map(rejection);
                    }
                } else if path.len() >= 2
                    && matches!(
                        path[path.len() - 2].as_str(),
                        "_rejected" | "rejected" | "rejection"
                    )
                {
                    let limit = match path.last().map(String::as_str) {
                        Some("attempted") => Some(TOOL_REJECTION_ATTEMPTED_MAX_CHARS),
                        Some("tool") => Some(TOOL_REJECTION_TOOL_MAX_CHARS),
                        Some("reason") => Some(TOOL_REJECTION_REASON_MAX_CHARS),
                        Some("kind") => Some(TOOL_REJECTION_KIND_MAX_CHARS),
                        _ => None,
                    };
                    if let (Some(limit), Some(Value::String(text))) =
                        (limit, op_obj.get_mut("value"))
                    {
                        if text.chars().count() > limit {
                            *text = truncate_chars(text, limit);
                        }
                    }
                } else if path.last().is_some_and(|tail| tail == "result") {
                    if let Some(Value::Object(result)) = op_obj.get_mut("value") {
                        normalize_tool_rejection_fields(result);
                    }
                } else if path.last().is_some_and(|tail| tail == "_round") {
                    if let Some(Value::Object(embedded)) = op_obj.get_mut("value") {
                        normalize_tool_round_rejections(embedded);
                    }
                }
            }
            _ => {}
        }
        true
    });
}

/// Private receipt added to the Worker event that closes an accepted provider round.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub round: u32,
    pub blocks: BTreeSet<String>,
}

impl Delivery {
    pub fn from_event(value: Option<&Value>, event: &Value) -> Result<Option<Self>, &'static str> {
        let Some(value) = value else { return Ok(None) };
        let invalid = "Steer delivery requires an accepted provider round";
        let delivery: Self = serde_json::from_value(value.clone()).map_err(|_| invalid)?;
        if delivery.round == 0
            || delivery.blocks.is_empty()
            || !delivery.blocks.iter().all(|block| {
                block
                    .strip_prefix(BLOCK_PREFIX)
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                    || is_report_block(block)
            })
            || event["type"] != "round_end"
            || event["roundNum"] != delivery.round
            || !matches!(
                event["reason"].as_str(),
                Some("complete" | "tool_calls" | "intent_stall")
            )
        {
            return Err(invalid);
        }
        Ok(Some(delivery))
    }
}

pub fn committed_record(record: &Value) -> Option<&str> {
    let block = record.get("blockId")?.as_str()?;
    (block.starts_with(BLOCK_PREFIX) || is_report_block(block)).then_some(block)
}

fn is_report_block(block: &str) -> bool {
    block
        .strip_prefix(REPORT_BLOCK_PREFIX)
        .is_some_and(crate::router_report_notice::is_relay_task_id)
}

pub fn confirm_records(
    previous: &Map<String, Value>,
    candidate: &mut Map<String, Value>,
    delivery: &Delivery,
) -> Result<(), &'static str> {
    let invalid = "Steer delivery does not match the Turn's committed pending blocks";
    let mut records = previous
        .get(COMMITTED_STEER_RECORDS)
        .and_then(Value::as_array)
        .ok_or(invalid)?
        .clone();
    let mut remaining: BTreeSet<&str> = delivery.blocks.iter().map(String::as_str).collect();
    for record in &mut records {
        let Some(block) = committed_record(record).filter(|block| delivery.blocks.contains(*block))
        else {
            continue;
        };
        if !remaining.remove(block) {
            return Err(invalid);
        }
        match record["deliveryState"].as_str() {
            Some("pending") => {
                record["deliveryState"] = json!("delivered");
                record["round"] = json!(delivery.round);
            }
            Some("delivered") if record["round"] == delivery.round => {}
            _ => return Err(invalid),
        }
    }
    if !remaining.is_empty() {
        return Err(invalid);
    }
    candidate.insert(COMMITTED_STEER_RECORDS.into(), Value::Array(records));
    Ok(())
}

pub fn has_committed_records(projection: &Map<String, Value>) -> bool {
    projection
        .get(COMMITTED_STEER_RECORDS)
        .and_then(Value::as_array)
        .is_some_and(|records| !records.is_empty())
}

pub fn preserve_omitted_records(
    previous: &Map<String, Value>,
    candidate: &mut Map<String, Value>,
) -> bool {
    if candidate.contains_key(COMMITTED_STEER_RECORDS) || !has_committed_records(previous) {
        return false;
    }
    candidate.insert(
        COMMITTED_STEER_RECORDS.into(),
        previous[COMMITTED_STEER_RECORDS].clone(),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_confirms_only_its_owned_pending_blocks_and_is_idempotent() {
        let acknowledged = format!("{BLOCK_PREFIX}first");
        let unrelated = format!("{BLOCK_PREFIX}second");
        let original = json!({"_userSteerInjects":[
            {"blockId":acknowledged,"deliveryState":"pending","author":{"actor":"human","text":"Original"}},
            {"blockId":unrelated,"deliveryState":"queued","previews":[{"text":"Second"}]},
        ]});
        let previous = original.as_object().unwrap();
        let event = json!({"type":"round_end","roundNum":2,"reason":"complete"});
        let both = json!({"round":2,"blocks":[acknowledged,unrelated]});
        let mut candidate = Map::new();
        assert_eq!(
            confirm_records(
                previous,
                &mut candidate,
                &Delivery::from_event(Some(&both), &event).unwrap().unwrap()
            )
            .unwrap_err(),
            "Steer delivery does not match the Turn's committed pending blocks"
        );
        assert!(candidate.is_empty());

        let exact = json!({"round":2,"blocks":[acknowledged]});
        assert_eq!(
            Delivery::from_event(
                Some(&exact),
                &json!({"type":"round_end","roundNum":2,"reason":"error"})
            )
            .unwrap_err(),
            "Steer delivery requires an accepted provider round"
        );
        let exact = Delivery::from_event(Some(&exact), &event).unwrap().unwrap();
        confirm_records(previous, &mut candidate, &exact).unwrap();
        let records = &candidate[COMMITTED_STEER_RECORDS];
        assert_eq!(records[0]["deliveryState"], "delivered");
        assert_eq!(records[0]["round"], 2);
        assert_eq!(
            records[0]["author"],
            original[COMMITTED_STEER_RECORDS][0]["author"]
        );
        assert_eq!(records[1], original[COMMITTED_STEER_RECORDS][1]);
        let mut replay = Map::new();
        confirm_records(&candidate, &mut replay, &exact).unwrap();
        assert_eq!(candidate, replay);
    }

    #[test]
    fn long_report_blocks_are_distinct_from_the_legacy_user_steer_lane() {
        let block = format!("{REPORT_BLOCK_PREFIX}router-relay:{}", "a".repeat(64));
        assert!(!block.starts_with(BLOCK_PREFIX));
        let previous = json!({"_userSteerInjects":[{"blockId":block,"deliveryState":"pending"}]});
        let receipt = json!({"round":1,"blocks":[block]});
        let event = json!({"type":"round_end","roundNum":1,"reason":"complete"});
        let delivery = Delivery::from_event(Some(&receipt), &event)
            .unwrap()
            .unwrap();
        let mut candidate = Map::new();
        confirm_records(previous.as_object().unwrap(), &mut candidate, &delivery).unwrap();
        assert_eq!(
            candidate[COMMITTED_STEER_RECORDS][0]["deliveryState"],
            "delivered"
        );
        let malformed =
            json!({"round":1,"blocks":[format!("{REPORT_BLOCK_PREFIX}router-relay:fake")]});
        assert_eq!(
            Delivery::from_event(Some(&malformed), &event).unwrap_err(),
            "Steer delivery requires an accepted provider round"
        );
    }

    #[test]
    fn projection_wire_hygiene_fixes_all_contract_violations() {
        let long_attempted = "a".repeat(400);
        let mut projection = json!({
            "content": "Wake notice",
            "text": "Wake notice",
            "_steerFallback": true,
            "input_actor": "virtual_user",
            "_requeuedFromSteer": "injection:user-steer:old-cmd",
            "undeclaredQueueEnvelope": {"x": 1},
            "author": {"actor": "virtual_user", "origin": {"initiator": "coordinator_wake"}},
            "origin": {"initiator": "coordinator_wake"},
            "_userSteerInjects": [{
                "blockId": "injection:user-steer:c1",
                "count": 1,
                "deliveryState": "pending",
                "previews": [{"text": "[Worker Settlement Notice]"}],
                "author": {"actor": "virtual_user", "origin": {"initiator": "coordinator_wake"}}
            }],
            "toolRounds": [{
                "toolCallId": "tc1",
                "toolName": "bash",
                "status": "rejected",
                "_rejected": {"kind": "tool_schema_rejected", "attempted": long_attempted},
                "rejection": {"kind": "tool_schema_rejected", "attempted": "b".repeat(300)}
            }]
        })
        .as_object()
        .unwrap()
        .clone();

        let mut storage_projection = projection.clone();
        normalize_projection_wire_hygiene(&mut storage_projection);
        assert!(storage_projection.get("input_actor").is_none());
        assert!(storage_projection.get("_requeuedFromSteer").is_none());
        assert!(storage_projection.get("undeclaredQueueEnvelope").is_some());

        enforce_turn_projection_wire_contract(&mut projection);

        assert!(projection.get("text").is_none());
        assert!(projection.get("author").is_none());
        assert!(projection.get("_steerFallback").is_none());
        assert!(projection.get("input_actor").is_none());
        assert!(projection.get("_requeuedFromSteer").is_none());
        assert!(projection.get("undeclaredQueueEnvelope").is_none());
        assert_eq!(projection["origin"]["blockId"], "origin");
        assert_eq!(projection["origin"]["initiator"], "proactive");
        assert_eq!(
            projection["_userSteerInjects"][0]["author"]["text"],
            "[Worker Settlement Notice]"
        );
        assert_eq!(
            projection["_userSteerInjects"][0]["author"]["origin"]["initiator"],
            "proactive"
        );
        assert_eq!(
            projection["toolRounds"][0]["_rejected"]["attempted"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            TOOL_REJECTION_ATTEMPTED_MAX_CHARS
        );
        assert_eq!(
            projection["toolRounds"][0]["rejection"]["attempted"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            TOOL_REJECTION_ATTEMPTED_MAX_CHARS
        );

        let mut patch = json!({
            "version": 1,
            "baseRevision": 1,
            "targetRevision": 2,
            "operations": [
                {"op": "set", "path": ["input_actor"], "value": "virtual_user"},
                {"op": "set", "path": ["_requeuedFromSteer"], "value": "injection:user-steer:c1"},
                {"op": "set", "path": ["author", "origin"], "value": {"initiator": "human"}},
                {"op": "set", "path": ["content"], "value": "Hello"}
            ]
        });
        normalize_patch_wire_hygiene(&mut patch);
        let ops = patch["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["path"], json!(["content"]));
    }

    #[test]
    fn normalize_origin_and_steer_author_strip_undeclared_keys_and_keep_all_ten_fields() {
        assert_eq!(VALID_ORIGIN_FIELDS.len(), 10);
        assert_eq!(ORIGIN_FORWARDED_FIELDS.len(), 7);

        let full_valid = json!({
            "blockId": "blk-1",
            "initiator": "peer",
            "sourceConversationId": "conv-src",
            "peerHuman": true,
            "brain": {"epicId": "e1", "answered": false},
            "autopilotRunId": "ap-1",
            "boardTaskId": "bt-1",
            "scheduledTaskId": "st-1",
            "channel": {"channel": "slack", "thread": "t-1"},
            "forwardedFrom": {
                "conversationId": "conv-root",
                "turnId": "turn-1",
                "steerId": "cmd-1",
                "instructionId": "ins-1",
                "questionId": "q-1",
                "question": "Ship?",
                "excerpt": "deadbeef"
            }
        });

        let mut origin = full_valid.as_object().unwrap().clone();
        origin.insert("sourceTurnId".to_owned(), json!("turn-leaked"));
        origin.insert("unexpectedField".to_owned(), json!(123));
        normalize_origin_object(&mut origin);
        assert_eq!(Value::Object(origin), full_valid);

        // `normalize_steer_author` sanitizes nested `origin` (for injection lanes).
        let mut author = json!({
            "actor": "human",
            "text": "hello",
            "extraAuthorKey": "drop-me",
            "origin": {
                "blockId": "blk-2",
                "initiator": "human",
                "sourceConversationId": "conv-src",
                "sourceTurnId": "turn-leaked"
            }
        });
        assert!(normalize_steer_author(&mut author, "fallback"));
        assert_eq!(
            author,
            json!({
                "actor": "human",
                "text": "hello",
                "origin": {
                    "blockId": "blk-2",
                    "initiator": "human",
                    "sourceConversationId": "conv-src"
                }
            })
        );

        // Folding legacy `author.origin` when `projection.origin` is absent must also strip `sourceTurnId`.
        let mut projection = json!({
            "content": "folded",
            "author": {
                "actor": "virtual_user",
                "origin": {
                    "initiator": "swarm",
                    "sourceTurnId": "turn-leaked",
                    "sourceConversationId": "conv-parent"
                }
            },
            "_inboxInjects": [{
                "blockId": "inbox-1",
                "author": {
                    "actor": "peer_unknown",
                    "text": "ping",
                    "origin": {
                        "initiator": "peer",
                        "sourceTurnId": "turn-leaked-2"
                    }
                }
            }]
        })
        .as_object()
        .unwrap()
        .clone();
        normalize_projection_wire_hygiene(&mut projection);
        assert_eq!(
            projection["origin"],
            json!({
                "blockId": "origin",
                "initiator": "swarm",
                "sourceConversationId": "conv-parent"
            })
        );
        assert_eq!(
            projection["_inboxInjects"][0]["author"]["origin"],
            json!({
                "blockId": "origin",
                "initiator": "peer"
            })
        );

        // Patch operations targeting undeclared `origin` subkeys are dropped.
        let mut patch = json!({
            "operations": [
                {"op": "set", "path": ["origin", "sourceTurnId"], "value": "leak"},
                {"op": "set", "path": ["origin", "boardTaskId"], "value": "bt-9"},
                {"op": "set", "path": ["origin"], "value": {"initiator": "peer", "sourceTurnId": "leak"}}
            ]
        });
        normalize_patch_wire_hygiene(&mut patch);
        assert_eq!(
            patch["operations"],
            json!([
                {"op": "set", "path": ["origin", "boardTaskId"], "value": "bt-9"},
                {"op": "set", "path": ["origin"], "value": {"blockId": "origin", "initiator": "peer"}}
            ])
        );
    }
}
