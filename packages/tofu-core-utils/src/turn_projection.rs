//! Pure-Rust turn projection normalization, stable segment preparation, and
//! lazy media/tool-document reference views.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::turn_steer::{ORIGIN_FORWARDED_FIELDS, VALID_ORIGIN_FIELDS};

use crate::pycompat::{
    canonical_image_ref, identity_text, is_synthetic_inbox_round, legacy_route_snapshot, py_eq,
    py_json_dumps, py_str, py_strip, py_truthy, strict_int, trim_tool_round_for_persist,
    MAX_LLM_ROUND_TEXT_CHARS,
};
use crate::turn_contracts::{
    bound_projection_completion_previews, legacy_turn_image_payload_desc, normalize_handoff_round,
    plan_execution_document, proposed_plan_document, BG_COMMAND_MAX_LEN, BG_RESULT_PREVIEW_MAX_LEN,
    MAX_TURN_IMAGES, MIN_LAZY_TURN_IMAGE_ENCODED_CHARS, VALID_INITIATORS,
};
use crate::turn_timeline::normalize_activity_timeline;

// ============================================================================
// 1. turn_projection_patch
// ============================================================================

pub const PROJECTION_PATCH_VERSION: i64 = 1;

const PROJECTION_IDENTITY_KEYS: &[&str] = &[
    "turnId",
    "attemptId",
    "_turnId",
    "_attemptId",
    "_msgId",
    "_taskId",
    "activeTaskId",
    "role",
    "_turnActor",
    "_turnKind",
    "_turnLaneId",
    "_turnStatus",
    "_turnSettlement",
    "_projectionRevision",
    "_commandPending",
    "branches",
];

pub const PUBLIC_PROJECTION_FIELDS: &[&str] = &[
    "content",
    "thinking",
    "toolRounds",
    "segments",
    "usage",
    "usageComplete",
    "apiRounds",
    "cost",
    "lastRoundUsage",
    "model",
    "preset",
    "providerId",
    "routeSnapshot",
    "thinkingDepth",
    "modifiedFiles",
    "modifiedFileList",
    "modifiedFilesTruncated",
    "fileChanges",
    "todoState",
    "waitingOn",
    "fallbackModel",
    "fallbackFrom",
    "fallbackReason",
    "fallbackKind",
    "translatedContent",
    "originalContent",
    "translation",
    "timestamp",
    "images",
    "attachments",
    "videos",
    "pdfTexts",
    "convRefs",
    "replyQuotes",
    "_branchLanes",
    "orchestration",
    "provenance",
    "_inboxInjects",
    "_peerInjects",
    "_userSteerInjects",
    "_bgCommandInjects",
    "backgroundCommand",
    "_stallNudges",
    "origin",
    "contextSnapshot",
    "compaction",
    "imageGeneration",
    "proposedPlan",
    "planExecution",
    "turnIntent",
    "wakeEvent",
    "controlOutcome",
    "usageRecovery",
    "activityTimeline",
    "timingTrace",
    "evidenceLedger",
    "rolledBack",
];

const ROLLED_BACK_FIELDS: &[&str] = &["blockId", "attemptId", "at", "content", "thinking"];
const ROLLED_BACK_MAX_ENTRIES: usize = 4;
const CHANNEL_ORIGIN_FIELDS: &[&str] = &["channel", "thread", "eventIds", "title"];
const BRAIN_FIELDS: &[&str] = &[
    "epicId",
    "epicTitle",
    "originatorConv",
    "originatorTitle",
    "route",
    "method",
    "answered",
];
const TRANSLATION_FIELDS: &[&str] = &[
    "status",
    "model",
    "error",
    "taskId",
    "statusMessage",
    "statusKind",
    "partial",
    "partialByRound",
    "sendFailure",
    "skippedReason",
];
const COMPACTION_FIELDS: &[&str] = &[
    "blockId",
    "archiveId",
    "conversationId",
    "trigger",
    "timestamp",
    "tokensBefore",
    "tokensAfter",
    "messagesBefore",
    "messagesAfter",
    "reductionPercent",
    "foldedToolRounds",
    "estimatedPromptTokens",
];
const IMAGE_GENERATION_FIELDS: &[&str] = &["blockId", "mode", "status", "results", "error"];
const IMAGE_RESULT_FIELDS: &[&str] = &[
    "ok",
    "prompt",
    "model",
    "providerId",
    "aspectRatio",
    "resolution",
    "imageUrl",
    "remoteImageUrl",
    "fileSize",
    "elapsedSeconds",
    "responseText",
    "error",
    "errorType",
];

fn copy_named_mapping(value: Option<&Value>, fields: &[&str]) -> Map<String, Value> {
    let Some(Value::Object(map)) = value else {
        return Map::new();
    };
    let mut out = Map::new();
    for (k, v) in map {
        if fields.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn positive_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.max(0))
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| (f.trunc() as i64).max(0))
            }
        }
        _ => None,
    }
}

fn legacy_initiator(projection: &Map<String, Value>) -> String {
    if let Some(Value::String(s)) = projection.get("_initiator") {
        if VALID_INITIATORS.contains(&s.as_str()) {
            return s.clone();
        }
    }
    let flag = |k: &str| projection.get(k).is_some_and(py_truthy);
    if flag("_peerMessage") {
        if flag("_peerHuman") {
            "operator"
        } else {
            "peer"
        }
    } else if flag("_isVirtualUser") || flag("_autopilotRunId") {
        "autopilot"
    } else if flag("_proactive") {
        "proactive"
    } else if flag("_timer") {
        "timer"
    } else if flag("_brainDispatch") {
        "brain"
    } else if flag("_swarmAutoContinue") {
        "swarm"
    } else {
        "human"
    }
    .to_owned()
}

fn normalize_origin(projection: &Map<String, Value>) -> Option<Value> {
    let mut origin = copy_named_mapping(projection.get("origin"), &VALID_ORIGIN_FIELDS);
    let mut brain = copy_named_mapping(origin.get("brain"), BRAIN_FIELDS);
    let legacy_brain = copy_named_mapping(projection.get("_brainEpic"), BRAIN_FIELDS);
    for (k, v) in legacy_brain {
        brain.insert(k, v);
    }
    if !brain.is_empty() {
        origin.insert("brain".into(), Value::Object(brain));
    } else {
        origin.shift_remove("brain");
    }
    let channel = copy_named_mapping(origin.get("channel"), CHANNEL_ORIGIN_FIELDS);
    if channel.get("channel").is_some_and(py_truthy) && channel.get("thread").is_some_and(py_truthy)
    {
        let mut norm_ch = Map::new();
        for (k, v) in channel {
            if k == "eventIds" {
                let ids = match v {
                    Value::Array(arr) => arr.iter().map(|i| Value::String(py_str(i))).collect(),
                    _ => Vec::new(),
                };
                norm_ch.insert(k, Value::Array(ids));
            } else {
                norm_ch.insert(k, Value::String(py_str(&v)));
            }
        }
        origin.insert("channel".into(), Value::Object(norm_ch));
    } else {
        origin.shift_remove("channel");
    }

    let raw_fwd = origin.shift_remove("forwardedFrom");
    let forwarded = copy_named_mapping(raw_fwd.as_ref(), &ORIGIN_FORWARDED_FIELDS);
    if forwarded.contains_key("conversationId")
        && forwarded.contains_key("turnId")
        && forwarded
            .values()
            .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        origin.insert("forwardedFrom".into(), Value::Object(forwarded));
    }

    let initiator = origin
        .get("initiator")
        .and_then(Value::as_str)
        .filter(|s| VALID_INITIATORS.contains(s))
        .map(str::to_owned)
        .unwrap_or_else(|| legacy_initiator(projection));
    let has_legacy_origin = [
        "_initiator",
        "_peerMessage",
        "_peerHuman",
        "_fromConv",
        "_brainDispatch",
        "_brainEpic",
        "_isVirtualUser",
        "_autopilotRunId",
        "_proactive",
        "_proactiveTaskId",
        "_timer",
        "_swarmAutoContinue",
        "_boardTaskId",
        "boardTaskId",
    ]
    .iter()
    .any(|k| projection.get(*k).is_some_and(|v| !v.is_null()));

    if initiator == "human" && origin.is_empty() && !has_legacy_origin {
        return None;
    }
    let block_id = origin
        .get("blockId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "origin".to_owned());
    origin.insert("blockId".into(), Value::String(block_id));
    origin.insert("initiator".into(), Value::String(initiator));

    let source_conv = origin
        .get("sourceConversationId")
        .filter(|v| py_truthy(v))
        .or_else(|| projection.get("_fromConv").filter(|v| py_truthy(v)));
    if let Some(sc) = source_conv {
        origin.insert("sourceConversationId".into(), Value::String(py_str(sc)));
    }
    if let Some(ph) = projection.get("_peerHuman") {
        if !ph.is_null() {
            origin.insert("peerHuman".into(), Value::Bool(py_truthy(ph)));
        }
    }
    for (target, legacy) in [
        ("autopilotRunId", "_autopilotRunId"),
        ("boardTaskId", "_boardTaskId"),
        ("scheduledTaskId", "_proactiveTaskId"),
    ] {
        let mut val = origin
            .get(target)
            .filter(|v| py_truthy(v))
            .or_else(|| projection.get(legacy).filter(|v| py_truthy(v)));
        if target == "boardTaskId" && val.is_none() {
            val = projection.get("boardTaskId").filter(|v| py_truthy(v));
        }
        if let Some(v) = val {
            origin.insert(target.into(), Value::String(py_str(v)));
        }
    }
    Some(Value::Object(origin))
}

fn normalize_translation(projection: &Map<String, Value>) -> Option<Value> {
    let mut translation = copy_named_mapping(projection.get("translation"), TRANSLATION_FIELDS);
    for (target, legacy) in [
        ("model", "_translateModel"),
        ("error", "_translateError"),
        ("taskId", "_translateTaskId"),
        ("statusMessage", "_translateStatus"),
        ("statusKind", "_translateStatusKind"),
        ("partial", "_translatePartial"),
        ("partialByRound", "_translatePartialByRound"),
        ("sendFailure", "_translateFailed"),
        ("skippedReason", "_translateSkippedReason"),
    ] {
        if let Some(v) = projection.get(legacy) {
            if !v.is_null() {
                translation.insert(target.into(), v.clone());
            }
        }
    }

    let done_present = projection.contains_key("_translateDone");
    let done = projection.get("_translateDone");
    if translation.get("error").is_some_and(|v| !v.is_null()) {
        translation.insert("status".into(), Value::String("failed".into()));
    } else if translation.get("skippedReason").is_some_and(py_truthy) {
        translation.insert("status".into(), Value::String("skipped".into()));
    } else if done == Some(&Value::Bool(true)) {
        translation.insert("status".into(), Value::String("completed".into()));
    } else if done == Some(&Value::Bool(false))
        || translation.get("taskId").is_some_and(py_truthy)
        || translation.get("partial").is_some_and(py_truthy)
    {
        translation.insert("status".into(), Value::String("pending".into()));
    } else if projection
        .get("translatedContent")
        .is_some_and(|v| !v.is_null())
        || projection
            .get("originalContent")
            .is_some_and(|v| !v.is_null())
    {
        translation
            .entry("status")
            .or_insert_with(|| Value::String("completed".into()));
    }

    if translation.is_empty() && !done_present {
        return None;
    }
    let status_ok = translation
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| matches!(s, "pending" | "completed" | "skipped" | "failed"));
    if !status_ok {
        translation.shift_remove("status");
    }
    if translation.is_empty() {
        None
    } else {
        Some(Value::Object(translation))
    }
}

fn normalize_context(projection: &Map<String, Value>) -> Option<Value> {
    if let Some(Value::Object(current)) = projection.get("contextSnapshot") {
        if let Some(Value::Object(snap)) = current.get("snapshot") {
            let block_id = current
                .get("blockId")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| "turn-context".to_owned());
            return Some(json!({
                "blockId": block_id,
                "snapshot": Value::Object(snap.clone()),
            }));
        }
    }
    if let Some(Value::Object(legacy)) = projection.get("_ctx") {
        return Some(json!({
            "blockId": "turn-context",
            "snapshot": Value::Object(legacy.clone()),
        }));
    }
    None
}

fn normalize_compaction(projection: &Map<String, Value>) -> Option<Value> {
    let mut compaction = copy_named_mapping(projection.get("compaction"), COMPACTION_FIELDS);
    let empty = Map::new();
    let marker = projection
        .get("_compactions")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let is_legacy = projection.get("_isCompactionSummary") == Some(&Value::Bool(true));
    if compaction.is_empty() && !is_legacy {
        return None;
    }
    let block_id = compaction
        .get("blockId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "compaction".to_owned());
    compaction.insert("blockId".into(), Value::String(block_id));

    let archive_src = projection
        .get("_compactionArchiveId")
        .filter(|v| py_truthy(v))
        .or_else(|| marker.get("archiveId"));
    for (key, val) in [
        ("archiveId", archive_src),
        ("conversationId", marker.get("convId")),
        ("trigger", marker.get("trigger")),
    ] {
        if key == "archiveId"
            && val.is_some_and(|v| {
                !v.is_null()
                    && tofu_contracts::compaction_archive::is_synthetic_archive_id(&py_str(v))
            })
        {
            compaction.remove(key);
            continue;
        }
        if let Some(v) = val {
            if !v.is_null() && v.as_str() != Some("") {
                compaction.insert(key.into(), Value::String(py_str(v)));
            }
        }
    }
    if compaction
        .get("archiveId")
        .and_then(Value::as_str)
        .is_some_and(tofu_contracts::compaction_archive::is_synthetic_archive_id)
    {
        compaction.remove("archiveId");
    }
    let folded = marker
        .get("foldedToolRounds")
        .filter(|v| py_truthy(v))
        .or_else(|| projection.get("_foldedToolRounds"));
    for (key, val) in [
        ("timestamp", marker.get("ts")),
        ("tokensBefore", marker.get("tokensBefore")),
        ("tokensAfter", marker.get("tokensAfter")),
        ("messagesBefore", marker.get("msgsBefore")),
        ("messagesAfter", marker.get("msgsAfter")),
        ("reductionPercent", marker.get("reductionPct")),
        ("foldedToolRounds", folded),
        (
            "estimatedPromptTokens",
            projection.get("_estimatedPromptTokens"),
        ),
    ] {
        if let Some(n) = positive_int(val) {
            compaction.insert(key.into(), Value::from(n));
        }
    }
    Some(Value::Object(compaction))
}

fn normalize_image_result(value: &Value) -> Option<Value> {
    let map = value.as_object()?;
    let mut result = copy_named_mapping(Some(value), IMAGE_RESULT_FIELDS);
    for (target, legacy) in [
        ("providerId", "provider_id"),
        ("aspectRatio", "aspect_ratio"),
        ("imageUrl", "image_url"),
        ("remoteImageUrl", "remote_image_url"),
        ("fileSize", "file_size"),
        ("elapsedSeconds", "elapsed"),
        ("responseText", "response_text"),
        ("errorType", "error_type"),
    ] {
        if !result.contains_key(target) {
            if let Some(v) = map.get(legacy) {
                if !v.is_null() {
                    result.insert(target.into(), v.clone());
                }
            }
        }
    }
    let ok_val = if let Some(v) = result.get("ok") {
        py_truthy(v)
    } else {
        map.get("image_url").is_some_and(py_truthy) || map.get("imageUrl").is_some_and(py_truthy)
    };
    result.insert("ok".into(), Value::Bool(ok_val));
    let prompt = result
        .get("prompt")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    result.insert("prompt".into(), Value::String(prompt));
    let model = result
        .get("model")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    result.insert("model".into(), Value::String(model));
    if let Some(el) = result.get("elapsedSeconds").cloned() {
        if !el.is_null() {
            let parsed = match &el {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => py_strip(s).parse::<f64>().ok(),
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            };
            match parsed.filter(|f| f.is_finite()) {
                Some(f) => {
                    result.insert("elapsedSeconds".into(), json!(f.max(0.0)));
                }
                None => {
                    result.shift_remove("elapsedSeconds");
                }
            }
        }
    }
    if let Some(fs) = result.get("fileSize").cloned() {
        if !fs.is_null() {
            match positive_int(Some(&fs)) {
                Some(n) => {
                    result.insert("fileSize".into(), Value::from(n));
                }
                None => {
                    result.shift_remove("fileSize");
                }
            }
        }
    }
    Some(Value::Object(result))
}

fn normalize_image_generation(projection: &Map<String, Value>) -> Option<Value> {
    let current = copy_named_mapping(projection.get("imageGeneration"), IMAGE_GENERATION_FIELDS);
    let legacy_single = projection.get("_igResult");
    let legacy_batch = projection.get("_igResults");
    let raw_results: Vec<Value> = match current.get("results") {
        Some(Value::Array(arr)) => arr.clone(),
        _ => match legacy_batch {
            Some(Value::Array(arr)) => arr.clone(),
            _ => match legacy_single {
                Some(v @ Value::Object(_)) => vec![v.clone()],
                _ => Vec::new(),
            },
        },
    };
    let results: Vec<Value> = raw_results
        .iter()
        .filter_map(normalize_image_result)
        .collect();
    let legacy_error = projection.get("_igError");
    let has_legacy = !results.is_empty()
        || projection.get("_isImageGen").is_some_and(py_truthy)
        || projection.get("_isImageEdit").is_some_and(py_truthy)
        || legacy_error.is_some_and(|v| !v.is_null())
        || projection.get("_igBatchPending").is_some_and(py_truthy);
    if current.is_empty() && !has_legacy {
        return None;
    }
    let mode = current
        .get("mode")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "generate" | "edit" | "batch"))
        .unwrap_or_else(|| {
            if legacy_batch.is_some_and(Value::is_array) {
                "batch"
            } else if projection.get("_isImageEdit").is_some_and(py_truthy) {
                "edit"
            } else {
                "generate"
            }
        });
    let status = current
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "running" | "completed" | "failed" | "cancelled"))
        .unwrap_or_else(|| {
            if projection.get("_igBatchPending").is_some_and(py_truthy) {
                "running"
            } else if legacy_error.is_some_and(|v| !v.is_null())
                || (!results.is_empty()
                    && !results.iter().any(|r| r.get("ok").is_some_and(py_truthy)))
            {
                "failed"
            } else {
                "completed"
            }
        });
    let block_id = current
        .get("blockId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "image-generation".to_owned());
    let mut out = Map::new();
    out.insert("blockId".into(), Value::String(block_id));
    out.insert("mode".into(), Value::String(mode.into()));
    out.insert("status".into(), Value::String(status.into()));
    out.insert("results".into(), Value::Array(results));
    if let Some(err) = current.get("error") {
        if !err.is_null() {
            out.insert("error".into(), err.clone());
        }
    }
    if let Some(err) = legacy_error {
        if !err.is_null() {
            out.insert("error".into(), err.clone());
        }
    }
    Some(Value::Object(out))
}

fn public_tool_round(item: &Map<String, Value>) -> Map<String, Value> {
    let mut round = item.clone();
    if round.get("results").is_some_and(Value::is_null) {
        round.shift_remove("results");
    }
    normalize_handoff_round(&round)
}

fn normalize_tool_rounds(value: &Value) -> Value {
    let Some(arr) = value.as_array() else {
        return value.clone();
    };
    let normalized = arr
        .iter()
        .map(|item| match item.as_object() {
            Some(map) => Value::Object(public_tool_round(map)),
            None => item.clone(),
        })
        .collect();
    Value::Array(normalized)
}

fn normalize_rolled_back(value: Option<&Value>) -> Option<Value> {
    let arr = value?.as_array()?;
    let mut normalized = Vec::new();
    for item in arr {
        let Some(map) = item.as_object() else {
            continue;
        };
        let mut entry = copy_named_mapping(Some(&Value::Object(map.clone())), ROLLED_BACK_FIELDS);
        if !entry
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            entry.shift_remove("content");
        }
        if !entry
            .get("thinking")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            entry.shift_remove("thinking");
        }
        if !entry.contains_key("content") && !entry.contains_key("thinking") {
            continue;
        }
        let block_id = entry
            .get("blockId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "rolled-back".to_owned());
        entry.insert("blockId".into(), Value::String(block_id));
        if let Some(aid) = entry.get("attemptId").cloned() {
            if !aid.is_null() {
                entry.insert("attemptId".into(), Value::String(py_str(&aid)));
            } else {
                entry.shift_remove("attemptId");
            }
        } else {
            entry.shift_remove("attemptId");
        }
        let at_ok = entry.get("at").and_then(strict_int).is_some_and(|n| n > 0);
        if !at_ok {
            entry.shift_remove("at");
        }
        normalized.push(Value::Object(entry));
    }
    if normalized.is_empty() {
        return None;
    }
    let start = normalized.len().saturating_sub(ROLLED_BACK_MAX_ENTRIES);
    Some(Value::Array(normalized.split_off(start)))
}

fn normalize_projection_document(
    raw: &Value,
    bg_command_limit: usize,
    bg_preview_limit: usize,
) -> Value {
    if let Some(s) = raw.as_str() {
        return json!({"content": s});
    }
    let Some(source) = raw.as_object() else {
        return json!({"content": ""});
    };
    let mut result = source.clone();
    bound_projection_completion_previews(&mut result, bg_command_limit, bg_preview_limit);
    for key in PROJECTION_IDENTITY_KEYS {
        result.shift_remove(*key);
    }
    if result.get("providerId").is_none_or(Value::is_null) {
        if let Some(pid) = result.get("provider_id").cloned() {
            if !pid.is_null() {
                result.insert("providerId".into(), pid);
            }
        }
    }
    result.shift_remove("provider_id");
    if !result.contains_key("content") && result.contains_key("text") {
        let text = result
            .get("text")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        result.insert("content".into(), text);
    }
    result
        .entry("content")
        .or_insert_with(|| Value::String(String::new()));
    if result.get("usage").is_some_and(Value::is_null) {
        result.shift_remove("usage");
    }
    if !result.get("routeSnapshot").is_some_and(Value::is_object) {
        let model_id = result
            .get("model")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let provider_id = result
            .get("providerId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let mid = py_strip(&model_id);
        let pid = py_strip(&provider_id);
        if !mid.is_empty() || !pid.is_empty() {
            result.insert("routeSnapshot".into(), legacy_route_snapshot(mid, pid, ""));
        }
    }
    if let Some(tr) = result.get("toolRounds").cloned() {
        result.insert("toolRounds".into(), normalize_tool_rounds(&tr));
    }
    if let Some(Value::Array(segments)) = result.get("segments").cloned() {
        let norm_segs: Vec<Value> = segments
            .into_iter()
            .map(|seg| {
                if let Some(mut sm) = seg.as_object().cloned() {
                    if let Some(Value::Object(r)) = sm.get("_round") {
                        let norm_r = public_tool_round(r);
                        sm.insert("_round".into(), Value::Object(norm_r));
                        return Value::Object(sm);
                    }
                }
                seg
            })
            .collect();
        result.insert("segments".into(), Value::Array(norm_segs));
    }

    if let Some(origin) = normalize_origin(source) {
        result.insert("origin".into(), origin);
    }
    if let Some(translation) = normalize_translation(source) {
        result.insert("translation".into(), translation);
    }
    if let Some(ctx) = normalize_context(source) {
        result.insert("contextSnapshot".into(), ctx);
    }
    if let Some(comp) = normalize_compaction(source) {
        result.insert("compaction".into(), comp);
    }
    if let Some(ig) = normalize_image_generation(source) {
        result.insert("imageGeneration".into(), ig);
    }
    match source
        .get("activityTimeline")
        .and_then(normalize_activity_timeline)
    {
        Some(tl) => {
            result.insert("activityTimeline".into(), tl);
        }
        None => {
            result.shift_remove("activityTimeline");
        }
    }
    let proposed_plan = match source.get("proposedPlan") {
        Some(raw_pp @ Value::Object(_)) => {
            proposed_plan_document(Some(raw_pp), true, source.get("content"))
        }
        _ => None,
    };
    match proposed_plan {
        Some(pp) => {
            result.insert("proposedPlan".into(), pp);
        }
        None => {
            result.shift_remove("proposedPlan");
        }
    }
    match source
        .get("planExecution")
        .and_then(plan_execution_document)
    {
        Some(pe) => {
            result.insert("planExecution".into(), pe);
        }
        None => {
            result.shift_remove("planExecution");
        }
    }
    match normalize_rolled_back(source.get("rolledBack")) {
        Some(rb) => {
            result.insert("rolledBack".into(), rb);
        }
        None => {
            result.shift_remove("rolledBack");
        }
    }

    let mut filtered = Map::new();
    for (k, v) in result {
        if PUBLIC_PROJECTION_FIELDS.contains(&k.as_str()) {
            filtered.insert(k, v);
        }
    }
    Value::Object(filtered)
}

// ============================================================================
// 2. turn_projection_segments
// ============================================================================

const SEGMENT_TYPES: &[&str] = &["text", "thinking", "tool_use", "system_note"];
const RESUMABLE_TURN_STATUSES: &[&str] = &["interrupted", "truncated"];
const BROWSER_TERMINAL_TURN_STATUSES: &[&str] =
    &["completed", "failed", "interrupted", "truncated"];
const SHARED_TOOL_DOCUMENT_TURN_STATUSES: &[&str] = &[
    "completed",
    "failed",
    "interrupted",
    "truncated",
    "pending",
    "running",
];
const BROWSER_PRIVATE_TOOL_ROUND_FIELDS: &[&str] = &[
    "_responsesItems",
    "_responses_items",
    "_anthropicContentBlocks",
    "_anthropic_content_blocks",
    "thinkingSignature",
];
const BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS: &[&str] = &["signature"];
const BROWSER_TIMING_TRACE_FIELDS: &[&str] = &[
    "version",
    "taskId",
    "running",
    "tEnd",
    "clockSource",
    "coverage",
    "coverageReason",
    "totalMs",
];
const BROWSER_API_ROUND_USAGE_FIELDS: &[&str] = &[
    "prompt_tokens",
    "input_tokens",
    "completion_tokens",
    "output_tokens",
    "cache_write_tokens",
    "cache_creation_input_tokens",
    "cache_read_tokens",
    "cache_read_input_tokens",
    "reasoning_tokens",
    "thinking_tokens",
    "total_tokens",
    "stream_elapsed_ms",
    "ttft_ms",
    "_dispatch",
    "_subscription_quota",
    "trace_id",
];
const BROWSER_API_ROUND_DISPATCH_FIELDS: &[&str] = &[
    "key",
    "key_tail",
    "model",
    "provider_id",
    "subscription_provider",
    "account_id",
    "account_label",
];
const BROWSER_API_ROUND_COST_FIELDS: &[&str] = &["costCny"];
const BROWSER_API_ROUND_WRITE_BREAKDOWN_FIELDS: &[&str] = &[
    "write",
    "prevOutput",
    "toolResults",
    "contextWrite",
    "recacheBody",
    "envelope",
    "readDrop",
    "capped",
];
const BROWSER_API_ROUND_PROMPT_ADMISSION_FIELDS: &[&str] = &[
    "action",
    "totalTokens",
    "messageTokens",
    "toolSchemaTokens",
    "targetTokens",
];
const NOTE_KINDS: &[&str] = &[
    "system-intervention",
    "session-context",
    "intent-stall",
    "context-injection",
    "todo-continuation",
    "deliberate-silence",
];
const NOTE_ACTIONS: &[&str] = &["tool-policy", "prompt", "stop", "continue"];

const SHARED_TOOL_DOCUMENT_MIN_BYTES: usize = 1024;
const SHARED_TOOL_DOCUMENT_MAX_DOCUMENTS: usize = 256;
const SHARED_TOOL_DOCUMENT_MAX_REFERENCES: usize = 4096;
const SNAPSHOT_DOCUMENT_REFS_FIELD: &str = "_snapshotDocumentRefs";

fn preserved_notes(value: Option<&Value>) -> Vec<Map<String, Value>> {
    let Some(Value::Array(arr)) = value else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr {
        let Some(map) = item.as_object() else {
            continue;
        };
        if map.get("type").and_then(Value::as_str) != Some("system_note") {
            continue;
        }
        if !map.get("text").is_some_and(Value::is_string) {
            continue;
        }
        let mut note = map.clone();
        if !note
            .get("noteKind")
            .and_then(Value::as_str)
            .is_some_and(|s| NOTE_KINDS.contains(&s))
        {
            note.insert(
                "noteKind".into(),
                Value::String("system-intervention".into()),
            );
        }
        let action_ok = match note.get("action") {
            None => true, // default 'prompt' is in NOTE_ACTIONS
            Some(v) => v.as_str().is_some_and(|s| NOTE_ACTIONS.contains(&s)),
        };
        if !action_ok {
            note.insert("action".into(), Value::String("prompt".into()));
        }
        let identity = note
            .get("blockId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref id) = identity {
            if seen.contains(id) {
                continue;
            }
            seen.insert(id.clone());
        }
        notes.push(note);
    }
    notes
}

fn valid_segment(item: &Value) -> Option<Map<String, Value>> {
    let map = item.as_object()?;
    let stype = map.get("type")?.as_str()?;
    if !SEGMENT_TYPES.contains(&stype) {
        return None;
    }
    let mut seg = map.clone();
    if matches!(stype, "text" | "thinking" | "system_note") {
        if !seg.get("text").is_some_and(Value::is_string) {
            return None;
        }
    } else {
        let result = seg.get("result")?.as_object()?;
        if result.contains_key("status") && !result.get("status").is_some_and(Value::is_string) {
            let mut clean = Map::new();
            for (k, v) in result {
                if k != "status" {
                    clean.insert(k.clone(), v.clone());
                }
            }
            seg.insert("result".into(), Value::Object(clean));
        }
    }
    Some(seg)
}

fn valid_segments(value: Option<&Value>) -> Option<Vec<Map<String, Value>>> {
    let arr = value?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(valid_segment(item)?);
    }
    Some(out)
}

fn fallback_block_id(segment: &Map<String, Value>, position: usize) -> String {
    let stype = segment
        .get("type")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "text".to_owned());
    if stype == "tool_use" {
        let call_id = segment
            .get("id")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let trimmed = py_strip(&call_id);
        if !trimmed.is_empty() {
            return format!("tool:{trimmed}");
        }
    }
    if segment.get("terminal").is_some_and(py_truthy) {
        return format!("{stype}:terminal");
    }
    if let Some(lr) = segment.get("llmRound").and_then(strict_int) {
        let (attempt_id, task_id) = execution_identity_map(segment);
        let scope = if !attempt_id.is_empty() {
            attempt_id
        } else {
            task_id
        };
        let prefix = if !scope.is_empty() {
            format!("attempt-{scope}:")
        } else {
            String::new()
        };
        return format!("{stype}:{prefix}llm-{lr}");
    }
    format!("{stype}:legacy-{position}")
}

fn stable_block_ids(segments: &[Map<String, Value>], reserved_ids: &HashSet<String>) -> Vec<Value> {
    let mut claimed: HashMap<String, usize> =
        reserved_ids.iter().map(|id| (id.clone(), 1)).collect();
    let mut normalized = Vec::with_capacity(segments.len());
    for (pos, src) in segments.iter().enumerate() {
        let declared = src.get("blockId").and_then(Value::as_str);
        let preferred = match declared {
            Some(s) if !py_strip(s).is_empty() => py_strip(s).to_owned(),
            _ => fallback_block_id(src, pos),
        };
        let occ = claimed.get(&preferred).copied().unwrap_or(0) + 1;
        claimed.insert(preferred.clone(), occ);
        let block_id = if occ == 1 {
            preferred
        } else {
            format!("{preferred}~{occ}")
        };
        let mut seg = src.clone();
        seg.insert("blockId".into(), Value::String(block_id));
        seg.shift_remove("_round");
        normalized.push(Value::Object(seg));
    }
    normalized
}

fn round_segment_call_id(round: &Value) -> String {
    let Some(map) = round.as_object() else {
        return String::new();
    };
    if is_synthetic_inbox_round(round) {
        return String::new();
    }
    let raw = map
        .get("toolCallId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    py_strip(&raw).to_owned()
}

fn segments_missing_tool_round(
    segments: &[Map<String, Value>],
    tool_rounds: Option<&Value>,
) -> bool {
    let Some(Value::Array(rounds)) = tool_rounds else {
        return false;
    };
    if rounds.is_empty() {
        return false;
    }
    let mut covered: HashMap<String, usize> = HashMap::new();
    for seg in segments {
        if seg.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let cid = seg
            .get("id")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let trimmed = py_strip(&cid).to_owned();
        if !trimmed.is_empty() {
            *covered.entry(trimmed).or_default() += 1;
        }
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for round in rounds {
        let cid = round_segment_call_id(round);
        if cid.is_empty() {
            continue;
        }
        let occ = seen.get(&cid).copied().unwrap_or(0) + 1;
        seen.insert(cid.clone(), occ);
        if occ > covered.get(&cid).copied().unwrap_or(0) {
            return true;
        }
    }
    false
}

fn normalize_injection_lane(records: &Value, channel: &str) -> Value {
    let Some(arr) = records.as_array() else {
        return records.clone();
    };
    let mut claimed: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(map) = item.as_object() else {
            out.push(item.clone());
            continue;
        };
        let mut rec = map.clone();
        let declared = rec.get("blockId").and_then(Value::as_str);
        let round_token = match rec.get("round").and_then(strict_int) {
            Some(r) => r.to_string(),
            None => "unknown".to_owned(),
        };
        let preferred = match declared {
            Some(s) if !py_strip(s).is_empty() => py_strip(s).to_owned(),
            _ => format!("injection:{channel}:round-{round_token}"),
        };
        let occ = claimed.get(&preferred).copied().unwrap_or(0) + 1;
        claimed.insert(preferred.clone(), occ);
        let bid = if occ == 1 {
            preferred
        } else {
            format!("{preferred}~{occ}")
        };
        rec.insert("blockId".into(), Value::String(bid));
        out.push(Value::Object(rec));
    }
    Value::Array(out)
}

fn normalize_sidecar_blocks(projection: &mut Map<String, Value>) -> HashSet<String> {
    let mut reserved = HashSet::new();
    for (field, fallback) in [
        ("origin", "origin"),
        ("contextSnapshot", "turn-context"),
        ("compaction", "compaction"),
        ("imageGeneration", "image-generation"),
        ("proposedPlan", "proposed-plan"),
        ("planExecution", "plan-execution"),
        ("activityTimeline", "activity-timeline"),
    ] {
        if let Some(Value::Object(sidecar)) = projection.get(field).cloned() {
            let mut norm = sidecar;
            let bid = norm
                .get("blockId")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| fallback.to_owned());
            norm.insert("blockId".into(), Value::String(bid.clone()));
            projection.insert(field.into(), Value::Object(norm));
            reserved.insert(bid);
        }
    }
    if [
        "images",
        "attachments",
        "videos",
        "pdfTexts",
        "convRefs",
        "replyQuotes",
    ]
    .iter()
    .any(|f| projection.get(*f).is_some_and(py_truthy))
    {
        reserved.insert("attachments".to_owned());
    }
    if let Some(Value::Object(prov)) = projection.get("provenance").cloned() {
        let mut pb = prov;
        let bid = pb
            .get("blockId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "provenance".to_owned());
        pb.insert("blockId".into(), Value::String(bid.clone()));
        projection.insert("provenance".into(), Value::Object(pb));
        reserved.insert(bid);
    }
    for (field, channel) in [
        ("_inboxInjects", "inbox"),
        ("_peerInjects", "peer"),
        ("_userSteerInjects", "user-steer"),
        ("_bgCommandInjects", "background-command"),
        ("_stallNudges", "stall-nudge"),
    ] {
        if let Some(val) = projection.get(field).cloned() {
            if !val.is_null() {
                let records = normalize_injection_lane(&val, channel);
                if let Some(arr) = records.as_array() {
                    for item in arr {
                        if let Some(bid) = item
                            .as_object()
                            .and_then(|m| m.get("blockId"))
                            .filter(|v| py_truthy(v))
                        {
                            reserved.insert(py_str(bid));
                        }
                    }
                }
                projection.insert(field.into(), records);
            }
        }
    }
    let file_changes = match projection.get("fileChanges") {
        Some(Value::Object(fc)) => Some(fc.clone()),
        _ => match projection.get("modifiedFileList") {
            Some(Value::Array(files)) if !files.is_empty() => {
                let raw_count = projection
                    .get("modifiedFiles")
                    .and_then(strict_int)
                    .unwrap_or(0);
                let mut fc = Map::new();
                fc.insert("blockId".into(), Value::String("file-changes".into()));
                fc.insert(
                    "count".into(),
                    Value::from(raw_count.max(files.len() as i64)),
                );
                fc.insert("state".into(), Value::String("applied".into()));
                fc.insert("files".into(), Value::Array(files.clone()));
                Some(fc)
            }
            _ => None,
        },
    };
    if let Some(Value::Array(rolled)) = projection.get("rolledBack").cloned() {
        let mut claimed: HashMap<String, usize> = HashMap::new();
        let mut norm_rolled = Vec::new();
        for item in rolled {
            let Some(map) = item.as_object() else {
                continue;
            };
            let mut rec = map.clone();
            let declared = rec.get("blockId").and_then(Value::as_str);
            let preferred = match declared {
                Some(s) if !py_strip(s).is_empty() => py_strip(s).to_owned(),
                _ => "rolled-back".to_owned(),
            };
            let occ = claimed.get(&preferred).copied().unwrap_or(0) + 1;
            claimed.insert(preferred.clone(), occ);
            let bid = if occ == 1 {
                preferred
            } else {
                format!("{preferred}~{occ}")
            };
            rec.insert("blockId".into(), Value::String(bid.clone()));
            reserved.insert(bid);
            norm_rolled.push(Value::Object(rec));
        }
        if !norm_rolled.is_empty() {
            projection.insert("rolledBack".into(), Value::Array(norm_rolled));
        }
    }
    if let Some(mut fc) = file_changes {
        let bid = fc
            .get("blockId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "file-changes".to_owned());
        fc.insert("blockId".into(), Value::String(bid.clone()));
        fc.entry("state")
            .or_insert_with(|| Value::String("applied".into()));
        projection.insert("fileChanges".into(), Value::Object(fc));
        reserved.insert(bid);
    }
    reserved
}

fn live_content_already_narrated(
    segments: &[Map<String, Value>],
    content: &str,
    status: &str,
) -> bool {
    if status != "running" || py_strip(content).is_empty() {
        return false;
    }
    for seg in segments.iter().rev() {
        if seg.get("type").and_then(Value::as_str) == Some("text")
            && !seg.get("terminal").is_some_and(py_truthy)
            && !seg.get("deliverable").is_some_and(py_truthy)
        {
            let seg_text = seg
                .get("text")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            return py_strip(&seg_text) == py_strip(content);
        }
    }
    false
}

fn drop_narrated_live_terminal_mirror(
    segments: Vec<Map<String, Value>>,
    projection: &Map<String, Value>,
    status: &str,
) -> Vec<Map<String, Value>> {
    let content = projection
        .get("content")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if !live_content_already_narrated(&segments, &content, status) {
        return segments;
    }
    segments
        .into_iter()
        .filter(|seg| {
            !(seg.get("type").and_then(Value::as_str) == Some("text")
                && (seg.get("terminal").is_some_and(py_truthy)
                    || seg.get("deliverable").is_some_and(py_truthy)))
        })
        .collect()
}

fn synchronize_terminal_blocks(
    segments: &mut Vec<Map<String, Value>>,
    projection: &Map<String, Value>,
    actor: &str,
    status: &str,
    ensure_assistant_text_placeholder: bool,
) {
    let content = projection
        .get("content")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let thinking = projection
        .get("thinking")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let mut terminal_text_idx = segments.iter().rposition(|seg| {
        seg.get("type").and_then(Value::as_str) == Some("text")
            && (seg.get("terminal").is_some_and(py_truthy)
                || seg.get("deliverable").is_some_and(py_truthy))
    });
    if terminal_text_idx.is_none()
        && (!content.is_empty() || (ensure_assistant_text_placeholder && actor != "human"))
        && !live_content_already_narrated(segments, &content, status)
    {
        let mut blk = Map::new();
        blk.insert("type".into(), Value::String("text".into()));
        blk.insert("blockId".into(), Value::String("text:terminal".into()));
        blk.insert("text".into(), Value::String(content.clone()));
        blk.insert("deliverable".into(), Value::Bool(true));
        blk.insert("terminal".into(), Value::Bool(true));
        segments.push(blk);
        terminal_text_idx = Some(segments.len() - 1);
    }
    if let Some(idx) = terminal_text_idx {
        let seg = &mut segments[idx];
        seg.insert("text".into(), Value::String(content));
        seg.insert("deliverable".into(), Value::Bool(true));
        seg.insert("terminal".into(), Value::Bool(true));
        if RESUMABLE_TURN_STATUSES.contains(&status) {
            seg.insert("resumable".into(), Value::Bool(true));
        } else {
            seg.shift_remove("resumable");
        }
    }
    let terminal_thinking_idx = segments.iter().rposition(|seg| {
        seg.get("type").and_then(Value::as_str) == Some("thinking")
            && seg.get("terminal").is_some_and(py_truthy)
    });
    if let Some(idx) = terminal_thinking_idx {
        segments[idx].insert("text".into(), Value::String(thinking));
    } else if !thinking.is_empty() {
        let mut blk = Map::new();
        blk.insert("type".into(), Value::String("thinking".into()));
        blk.insert("blockId".into(), Value::String("thinking:terminal".into()));
        blk.insert("text".into(), Value::String(thinking));
        blk.insert("deliverable".into(), Value::Bool(false));
        blk.insert("terminal".into(), Value::Bool(true));
        match terminal_text_idx {
            None => segments.push(blk),
            Some(idx) => segments.insert(idx, blk),
        }
    }
}

fn unique_rounds_by_call_id(tool_rounds: Option<&Value>) -> HashMap<String, usize> {
    let Some(Value::Array(arr)) = tool_rounds else {
        return HashMap::new();
    };
    let mut indexed: HashMap<String, usize> = HashMap::new();
    let mut duplicates: HashSet<String> = HashSet::new();
    for (idx, r) in arr.iter().enumerate() {
        let Some(map) = r.as_object() else {
            continue;
        };
        let raw = map
            .get("toolCallId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let cid = py_strip(&raw).to_owned();
        if cid.is_empty() {
            continue;
        }
        if indexed.contains_key(&cid) {
            duplicates.insert(cid);
            continue;
        }
        indexed.insert(cid, idx);
    }
    for dup in duplicates {
        indexed.remove(&dup);
    }
    indexed
}

fn tool_segment_id_counts(segments: &[Map<String, Value>]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for seg in segments {
        if seg.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let raw = seg
            .get("id")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let cid = py_strip(&raw).to_owned();
        if !cid.is_empty() {
            *counts.entry(cid).or_default() += 1;
        }
    }
    counts
}

fn execution_identity_map(map: &Map<String, Value>) -> (String, String) {
    let attempt = map
        .get("attemptId")
        .filter(|v| py_truthy(v))
        .or_else(|| map.get("_attemptId"));
    let task = map
        .get("taskId")
        .filter(|v| py_truthy(v))
        .or_else(|| map.get("_taskId"));
    (identity_text(attempt), identity_text(task))
}

fn execution_llm_round_map(map: &Map<String, Value>) -> Option<Value> {
    let raw = map.get("llmRound")?;
    if let Some(i) = strict_int(raw) {
        return Some(Value::from(i));
    }
    if let Some(s) = raw.as_str() {
        let normalized = py_strip(s);
        if !normalized.is_empty() && normalized.chars().count() <= MAX_LLM_ROUND_TEXT_CHARS {
            return Some(Value::String(normalized.to_owned()));
        }
    }
    None
}

fn tool_segment_matches_round(segment: &Map<String, Value>, round: &Map<String, Value>) -> bool {
    let seg_id = segment
        .get("id")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let rnd_id = round
        .get("toolCallId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let seg_id = py_strip(&seg_id);
    let rnd_id = py_strip(&rnd_id);
    if seg_id.is_empty() || seg_id != rnd_id {
        return false;
    }
    let seg_name = segment
        .get("name")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let rnd_name = round
        .get("toolName")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let seg_name = py_strip(&seg_name);
    let rnd_name = py_strip(&rnd_name);
    if !seg_name.is_empty() && !rnd_name.is_empty() && seg_name != rnd_name {
        return false;
    }
    let has_in = segment.contains_key("input");
    let has_args = round.contains_key("toolArgs");
    if has_in != has_args
        || (has_in
            && !py_eq(
                segment.get("input").unwrap_or(&Value::Null),
                round.get("toolArgs").unwrap_or(&Value::Null),
            ))
    {
        return false;
    }
    let (seg_att, seg_task) = execution_identity_map(segment);
    let (rnd_att, rnd_task) = execution_identity_map(round);
    if !seg_att.is_empty() && !rnd_att.is_empty() && seg_att != rnd_att {
        return false;
    }
    if !seg_task.is_empty() && !rnd_task.is_empty() && seg_task != rnd_task {
        return false;
    }
    let seg_scope = if !seg_att.is_empty() {
        &seg_att
    } else {
        &seg_task
    };
    let rnd_scope = if !rnd_att.is_empty() {
        &rnd_att
    } else {
        &rnd_task
    };
    if !seg_scope.is_empty() && !rnd_scope.is_empty() && seg_scope != rnd_scope {
        return false;
    }
    let seg_lr = execution_llm_round_map(segment);
    let rnd_lr = execution_llm_round_map(round);
    if let (Some(a), Some(b)) = (seg_lr, rnd_lr) {
        if !py_eq(&a, &b) {
            return false;
        }
    }
    true
}

fn segment_result_matches_round(seg_result: Option<&Value>, round: &Map<String, Value>) -> bool {
    let Some(Value::Object(sm_res)) = seg_result else {
        return false;
    };
    let source = round.get("result").and_then(Value::as_object);
    let explicitly_compacted = round_has_explicit_payload_compaction(round);
    let src_has_content = source.is_some_and(|s| s.contains_key("content"));
    let src_has_model_content = source.is_some_and(|s| s.contains_key("modelContent"));
    let src_has_status = source.is_some_and(|s| s.contains_key("status"));

    let expected_content =
        if (explicitly_compacted || !src_has_content) && round.contains_key("toolContent") {
            round.get("toolContent")
        } else {
            source.and_then(|s| s.get("content"))
        };
    let expected_model_content =
        if round.get("toolModelContent").is_some_and(|v| !v.is_null()) && !explicitly_compacted {
            round.get("toolModelContent")
        } else if explicitly_compacted {
            None
        } else {
            source.and_then(|s| s.get("modelContent"))
        };
    let expected_status =
        if (explicitly_compacted || !src_has_status) && round.contains_key("status") {
            round.get("status")
        } else {
            source.and_then(|s| s.get("status"))
        };

    let mut expected_len = source.map_or(0, Map::len);
    if expected_content.is_some() && !src_has_content {
        expected_len += 1;
    }
    if expected_model_content.is_some() && !src_has_model_content {
        expected_len += 1;
    } else if expected_model_content.is_none() && src_has_model_content {
        expected_len -= 1;
    }
    if expected_status.is_some() && !src_has_status {
        expected_len += 1;
    }
    if sm_res.len() != expected_len {
        return false;
    }
    for (k, v) in sm_res {
        let expected = match k.as_str() {
            "content" => expected_content,
            "modelContent" => expected_model_content,
            "status" => expected_status,
            _ => source.and_then(|s| s.get(k)),
        };
        if !expected.is_some_and(|ev| py_eq(v, ev)) {
            return false;
        }
    }
    true
}

fn round_has_explicit_payload_compaction(round: &Map<String, Value>) -> bool {
    round.get("compactionLayer").and_then(Value::as_str) == Some("L1")
        || round.get("_persistCompacted") == Some(&Value::Bool(true))
}

fn segment_result_from_round(round: &Map<String, Value>) -> Map<String, Value> {
    let source = round.get("result").and_then(Value::as_object);
    let mut result = source.cloned().unwrap_or_default();
    let explicitly_compacted = round_has_explicit_payload_compaction(round);
    let has_content = source.is_some_and(|s| s.contains_key("content"));
    let has_status = source.is_some_and(|s| s.contains_key("status"));
    if (explicitly_compacted || !has_content) && round.contains_key("toolContent") {
        result.insert("content".into(), round["toolContent"].clone());
    }
    if round.get("toolModelContent").is_some_and(|v| !v.is_null()) && !explicitly_compacted {
        result.insert("modelContent".into(), round["toolModelContent"].clone());
    } else if explicitly_compacted {
        result.shift_remove("modelContent");
    }
    if (explicitly_compacted || !has_status) && round.contains_key("status") {
        result.insert("status".into(), round["status"].clone());
    }
    result
}

fn synchronize_compacted_tool_segment_results(
    segments: Vec<Map<String, Value>>,
    tool_rounds: Option<&Value>,
) -> Vec<Map<String, Value>> {
    let Some(Value::Array(rounds)) = tool_rounds else {
        return segments;
    };
    let any_compacted = rounds
        .iter()
        .filter_map(Value::as_object)
        .any(round_has_explicit_payload_compaction);
    if !any_compacted {
        return segments;
    }
    let rounds_by_id = unique_rounds_by_call_id(tool_rounds);
    let seg_counts = tool_segment_id_counts(&segments);
    if rounds_by_id.is_empty() || seg_counts.is_empty() {
        return segments;
    }
    segments
        .into_iter()
        .map(|mut seg| {
            if seg.get("type").and_then(Value::as_str) != Some("tool_use") {
                return seg;
            }
            let raw_id = seg
                .get("id")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let cid = py_strip(&raw_id);
            if cid.is_empty() || seg_counts.get(cid).copied() != Some(1) {
                return seg;
            }
            let Some(&r_idx) = rounds_by_id.get(cid) else {
                return seg;
            };
            let Some(round_map) = rounds[r_idx].as_object() else {
                return seg;
            };
            if !round_has_explicit_payload_compaction(round_map)
                || !tool_segment_matches_round(&seg, round_map)
            {
                return seg;
            }
            let round_res = segment_result_from_round(round_map);
            if !round_res.contains_key("content") {
                return seg;
            }
            if let Some(Value::Object(mut cur_res)) = seg.get("result").cloned() {
                cur_res.insert("content".into(), round_res["content"].clone());
                if let Some(st) = round_res.get("status") {
                    cur_res.insert("status".into(), st.clone());
                }
                seg.insert("result".into(), Value::Object(cur_res));
            }
            seg
        })
        .collect()
}

/// Phase 1 of `projection_with_stable_segments`: normalizes projection + sidecars,
/// validates segments, checks for missing tool rounds, and returns either a
/// completed projection or an action request (`assemble` / `append_missing_live` / `merge_notes`).
pub fn stable_segments_prepare(
    raw_projection: &Value,
    actor: &str,
    status: &str,
    has_injected_notes: bool,
) -> Value {
    let norm = normalize_projection_document(
        raw_projection,
        BG_COMMAND_MAX_LEN,
        BG_RESULT_PREVIEW_MAX_LEN,
    );
    let mut projection = norm.as_object().cloned().unwrap_or_default();
    let reserved_ids = normalize_sidecar_blocks(&mut projection);
    let normalized_actor = if actor.is_empty() { "assistant" } else { actor };
    let normalized_status = status;

    let mut segments_opt = valid_segments(projection.get("segments"));
    let preserved = preserved_notes(projection.get("segments"));
    if let Some(segs) = segments_opt {
        let mut notes_by_id: HashMap<String, Map<String, Value>> = HashMap::new();
        for note in &preserved {
            if let Some(bid) = note.get("blockId").and_then(Value::as_str) {
                if !bid.is_empty() {
                    notes_by_id.insert(bid.to_owned(), note.clone());
                }
            }
        }
        let mut seen_notes: HashSet<Option<String>> = HashSet::new();
        let mut norm_segs = Vec::with_capacity(segs.len());
        for mut item in segs {
            if item.get("type").and_then(Value::as_str) == Some("system_note") {
                let identity = item
                    .get("blockId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if identity.is_some() && seen_notes.contains(&identity) {
                    continue;
                }
                seen_notes.insert(identity.clone());
                if let Some(id) = identity {
                    if let Some(saved) = notes_by_id.get(&id) {
                        item = saved.clone();
                    }
                }
            }
            norm_segs.push(item);
        }
        segments_opt = Some(norm_segs);
    }

    let mut action = "done";
    let mut missing_round_positions: Vec<usize> = Vec::new();
    if let Some(ref mut segs) = segments_opt {
        if segments_missing_tool_round(segs, projection.get("toolRounds")) {
            if normalized_status == "running" {
                synchronize_terminal_blocks(
                    segs,
                    &projection,
                    normalized_actor,
                    normalized_status,
                    false,
                );
                // Compute missing positions
                let mut covered: HashMap<String, usize> = HashMap::new();
                for seg in segs.iter() {
                    if seg.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let cid = seg
                        .get("id")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    let t = py_strip(&cid).to_owned();
                    if !t.is_empty() {
                        *covered.entry(t).or_default() += 1;
                    }
                }
                if let Some(Value::Array(rounds)) = projection.get("toolRounds") {
                    let mut seen: HashMap<String, usize> = HashMap::new();
                    for (pos, r) in rounds.iter().enumerate() {
                        if !r.is_object() {
                            continue;
                        }
                        let cid = round_segment_call_id(r);
                        if cid.is_empty() {
                            continue;
                        }
                        let occ = seen.get(&cid).copied().unwrap_or(0) + 1;
                        seen.insert(cid.clone(), occ);
                        if occ <= covered.get(&cid).copied().unwrap_or(0) {
                            continue;
                        }
                        missing_round_positions.push(pos);
                        *covered.entry(cid).or_default() += 1;
                    }
                }
                if !missing_round_positions.is_empty() {
                    action = "append_missing_live";
                }
            } else {
                segments_opt = None;
            }
        }
    }

    let Some(mut segs) = segments_opt else {
        let mut reserved_vec: Vec<String> = reserved_ids.into_iter().collect();
        reserved_vec.sort();
        return json!({
            "action": "assemble",
            "projection": Value::Object(projection),
            "preservedNotes": preserved.into_iter().map(Value::Object).collect::<Vec<_>>(),
            "reservedIds": reserved_vec,
        });
    };
    if action == "append_missing_live" {
        let mut reserved_vec: Vec<String> = reserved_ids.into_iter().collect();
        reserved_vec.sort();
        return json!({
            "action": "append_missing_live",
            "projection": Value::Object(projection),
            "segments": segs.into_iter().map(Value::Object).collect::<Vec<_>>(),
            "missingRoundPositions": missing_round_positions,
            "reservedIds": reserved_vec,
        });
    }

    synchronize_terminal_blocks(
        &mut segs,
        &projection,
        normalized_actor,
        normalized_status,
        true,
    );
    segs = synchronize_compacted_tool_segment_results(segs, projection.get("toolRounds"));
    segs = drop_narrated_live_terminal_mirror(segs, &projection, normalized_status);
    if has_injected_notes {
        let mut reserved_vec: Vec<String> = reserved_ids.into_iter().collect();
        reserved_vec.sort();
        return json!({
            "action": "merge_notes",
            "projection": Value::Object(projection),
            "segments": segs.into_iter().map(Value::Object).collect::<Vec<_>>(),
            "reservedIds": reserved_vec,
        });
    }
    projection.insert(
        "segments".into(),
        Value::Array(stable_block_ids(&segs, &reserved_ids)),
    );
    json!({
        "action": "done",
        "projection": Value::Object(projection),
    })
}

/// Phase 2 of `projection_with_stable_segments`: synchronize terminal/compacted/mirror
/// blocks and assign stable block IDs.
pub fn stable_segments_finalize(
    projection: &Value,
    segments: &Value,
    actor: &str,
    status: &str,
    reserved_ids: &[String],
    run_sync: bool,
) -> Value {
    let mut proj = projection.as_object().cloned().unwrap_or_default();
    let mut segs: Vec<Map<String, Value>> = segments
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    let reserved: HashSet<String> = reserved_ids.iter().cloned().collect();
    if run_sync {
        let normalized_actor = if actor.is_empty() { "assistant" } else { actor };
        synchronize_terminal_blocks(&mut segs, &proj, normalized_actor, status, true);
        segs = synchronize_compacted_tool_segment_results(segs, proj.get("toolRounds"));
        segs = drop_narrated_live_terminal_mirror(segs, &proj, status);
    }
    proj.insert(
        "segments".into(),
        Value::Array(stable_block_ids(&segs, &reserved)),
    );
    Value::Object(proj)
}

// --- Provider replay stripping ---

fn item_without_keys(item: &Value, keys: &[&str]) -> (Value, bool) {
    let Some(map) = item.as_object() else {
        return (item.clone(), false);
    };
    if !keys.iter().any(|k| map.contains_key(*k)) {
        return (item.clone(), false);
    }
    let mut out = Map::new();
    for (k, v) in map {
        if !keys.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    (Value::Object(out), true)
}

fn items_without_keys(items: &Value, keys: &[&str]) -> (Value, bool) {
    let Some(arr) = items.as_array() else {
        return (items.clone(), false);
    };
    let mut any_changed = false;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let (v, c) = item_without_keys(item, keys);
        any_changed |= c;
        out.push(v);
    }
    if !any_changed {
        return (items.clone(), false);
    }
    (Value::Array(out), true)
}

fn projection_without_provider_replay(projection: &Value) -> (Value, bool) {
    let Some(map) = projection.as_object() else {
        return (projection.clone(), false);
    };
    let mut out: Option<Map<String, Value>> = None;
    for (field, keys) in [
        ("toolRounds", BROWSER_PRIVATE_TOOL_ROUND_FIELDS),
        ("segments", BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS),
    ] {
        if let Some(val) = map.get(field) {
            let (stripped, changed) = items_without_keys(val, keys);
            if changed {
                out.get_or_insert_with(|| map.clone())
                    .insert(field.into(), stripped);
            }
        }
    }
    match out {
        Some(m) => (Value::Object(m), true),
        None => (projection.clone(), false),
    }
}

pub fn turn_without_provider_replay(turn: &Value) -> (Value, bool) {
    let Some(map) = turn.as_object() else {
        return (turn.clone(), false);
    };
    let Some(proj @ Value::Object(_)) = map.get("projection") else {
        return (turn.clone(), false);
    };
    let (stripped, changed) = projection_without_provider_replay(proj);
    if !changed {
        return (turn.clone(), false);
    }
    let mut out = map.clone();
    out.insert("projection".into(), stripped);
    (Value::Object(out), true)
}

fn items_without_keys_in_place(items: &mut Value, keys: &[&str]) -> bool {
    let Some(arr) = items.as_array_mut() else {
        return false;
    };
    let mut any_changed = false;
    for item in arr.iter_mut() {
        if let Some(map) = item.as_object_mut() {
            for k in keys {
                if map.shift_remove(*k).is_some() {
                    any_changed = true;
                }
            }
        }
    }
    any_changed
}

/// Zero-clone in-place counterpart of [`turn_without_provider_replay`].
pub fn turn_without_provider_replay_in_place(turn: &mut Value) -> bool {
    let Some(proj) = turn
        .as_object_mut()
        .and_then(|map| map.get_mut("projection"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    for (field, keys) in [
        ("toolRounds", BROWSER_PRIVATE_TOOL_ROUND_FIELDS),
        ("segments", BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS),
    ] {
        if let Some(val) = proj.get_mut(field) {
            changed |= items_without_keys_in_place(val, keys);
        }
    }
    changed
}

// --- Browser reference views ---

fn closed_world_mapping(value: &Value, fields: &[&str]) -> (Value, bool) {
    let Some(map) = value.as_object() else {
        return (value.clone(), false);
    };
    if map.keys().all(|k| fields.contains(&k.as_str())) {
        return (value.clone(), false);
    }
    let mut out = Map::new();
    for (k, v) in map {
        if fields.contains(&k.as_str()) {
            out.insert(k.clone(), v.clone());
        }
    }
    (Value::Object(out), true)
}

fn timing_trace_for_browser(trace: &Value) -> (Value, bool) {
    let Some(map) = trace.as_object() else {
        return (trace.clone(), false);
    };
    let keep_spans = map
        .get("spans")
        .and_then(Value::as_array)
        .is_some_and(|spans| {
            spans.iter().any(|s| {
                s.as_object()
                    .and_then(|m| m.get("kind"))
                    .and_then(Value::as_str)
                    == Some("compaction")
            })
        });
    if map
        .keys()
        .all(|k| BROWSER_TIMING_TRACE_FIELDS.contains(&k.as_str()) || (keep_spans && k == "spans"))
    {
        return (trace.clone(), false);
    }
    let mut out = Map::new();
    for (k, v) in map {
        if BROWSER_TIMING_TRACE_FIELDS.contains(&k.as_str()) || (keep_spans && k == "spans") {
            out.insert(k.clone(), v.clone());
        }
    }
    (Value::Object(out), true)
}

fn api_round_usage_for_browser(usage: &Value) -> (Value, bool) {
    let Some(map) = usage.as_object() else {
        return (usage.clone(), false);
    };
    let mut changed = !map
        .keys()
        .all(|k| BROWSER_API_ROUND_USAGE_FIELDS.contains(&k.as_str()));
    let mut out = Map::new();
    for (k, v) in map {
        if !BROWSER_API_ROUND_USAGE_FIELDS.contains(&k.as_str()) {
            continue;
        }
        if k == "_dispatch" {
            let (disp, disp_changed) = closed_world_mapping(v, BROWSER_API_ROUND_DISPATCH_FIELDS);
            changed |= disp_changed;
            out.insert(k.clone(), disp);
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    if !changed {
        return (usage.clone(), false);
    }
    (Value::Object(out), true)
}

fn api_rounds_for_browser(api_rounds: &Value) -> (Value, bool) {
    let Some(arr) = api_rounds.as_array() else {
        return (api_rounds.clone(), false);
    };
    let mut changed = false;
    let mut projected = Vec::with_capacity(arr.len());
    for source in arr {
        let Some(map) = source.as_object() else {
            projected.push(source.clone());
            continue;
        };
        let wb = map.get("writeBreakdown").unwrap_or(&Value::Null);
        let (b_wb, wb_c) = closed_world_mapping(wb, BROWSER_API_ROUND_WRITE_BREAKDOWN_FIELDS);
        let pa = map.get("promptAdmission").unwrap_or(&Value::Null);
        let (b_pa, pa_c) = closed_world_mapping(pa, BROWSER_API_ROUND_PROMPT_ADMISSION_FIELDS);
        let usage = map.get("usage").unwrap_or(&Value::Null);
        let (b_usage, usage_c) = api_round_usage_for_browser(usage);
        let cost = map.get("cost");
        let (b_cost, cost_c): (Option<Value>, bool) = match cost {
            Some(Value::Object(cm)) => {
                if cm
                    .keys()
                    .all(|k| BROWSER_API_ROUND_COST_FIELDS.contains(&k.as_str()))
                {
                    (None, false)
                } else {
                    let mut pc = Map::new();
                    for (k, v) in cm {
                        if BROWSER_API_ROUND_COST_FIELDS.contains(&k.as_str()) {
                            pc.insert(k.clone(), v.clone());
                        }
                    }
                    if pc.is_empty() {
                        (Some(Value::Null), true)
                    } else {
                        (Some(Value::Object(pc)), true)
                    }
                }
            }
            _ => (None, false),
        };
        if !wb_c && !pa_c && !usage_c && !cost_c {
            projected.push(source.clone());
            continue;
        }
        let mut rec = map.clone();
        if usage_c {
            rec.insert("usage".into(), b_usage);
        }
        if wb_c {
            rec.insert("writeBreakdown".into(), b_wb);
        }
        if pa_c {
            rec.insert("promptAdmission".into(), b_pa);
        }
        if cost_c {
            match b_cost {
                Some(Value::Null) | None => {
                    rec.shift_remove("cost");
                }
                Some(v) => {
                    rec.insert("cost".into(), v);
                }
            }
        }
        projected.push(Value::Object(rec));
        changed = true;
    }
    if !changed {
        return (api_rounds.clone(), false);
    }
    (Value::Array(projected), true)
}

fn tool_rounds_for_browser(tool_rounds: &Value, omit_provider_replay: bool) -> (Value, bool) {
    let Some(arr) = tool_rounds.as_array() else {
        return (tool_rounds.clone(), false);
    };
    let restorable = unique_rounds_by_call_id(Some(tool_rounds));
    let mut changed = false;
    let mut projected = Vec::with_capacity(arr.len());
    for (idx, source) in arr.iter().enumerate() {
        let Some(src_map) = source.as_object() else {
            projected.push(source.clone());
            continue;
        };
        let (trimmed, trim_c) = trim_tool_round_for_persist(source);
        let raw_cid = src_map
            .get("toolCallId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let cid = py_strip(&raw_cid);
        let omit_round_replay = omit_provider_replay && restorable.get(cid).copied() == Some(idx);
        let Some(trimmed_map) = trimmed.as_object() else {
            projected.push(trimmed);
            changed |= trim_c;
            continue;
        };
        let has_private = omit_round_replay
            && BROWSER_PRIVATE_TOOL_ROUND_FIELDS
                .iter()
                .any(|k| trimmed_map.contains_key(*k));
        if !trim_c && !has_private {
            projected.push(source.clone());
            continue;
        }
        let mut rec = Map::new();
        for (k, v) in trimmed_map {
            if omit_round_replay && BROWSER_PRIVATE_TOOL_ROUND_FIELDS.contains(&k.as_str()) {
                continue;
            }
            rec.insert(k.clone(), v.clone());
        }
        projected.push(Value::Object(rec));
        changed = true;
    }
    if !changed {
        return (tool_rounds.clone(), false);
    }
    (Value::Array(projected), true)
}

pub fn projection_with_reference_tool_segments(
    stable_projection: &Value,
    status: &str,
) -> (Value, bool) {
    if !BROWSER_TERMINAL_TURN_STATUSES.contains(&status) {
        return (stable_projection.clone(), false);
    }
    let Some(proj) = stable_projection.as_object() else {
        return (stable_projection.clone(), false);
    };
    let completed = status == "completed";
    let empty_val = Value::Null;
    let source_rounds = proj.get("toolRounds").unwrap_or(&empty_val);
    let (browser_rounds, rounds_c) = tool_rounds_for_browser(source_rounds, true);
    let source_api_rounds = proj.get("apiRounds").unwrap_or(&empty_val);
    let (browser_api_rounds, api_rounds_c) = api_rounds_for_browser(source_api_rounds);
    let rounds_by_id = unique_rounds_by_call_id(Some(&browser_rounds));
    let rounds_arr = browser_rounds.as_array();

    let source_timing_trace = proj.get("timingTrace").unwrap_or(&empty_val);
    let (browser_timing_trace, trace_c) = timing_trace_for_browser(source_timing_trace);

    let segments = proj.get("segments").and_then(Value::as_array);
    let mut seg_id_counts: HashMap<String, usize> = HashMap::new();
    if let Some(segs) = segments {
        for seg in segs {
            if let Some(m) = seg.as_object() {
                if m.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let raw = m
                        .get("id")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    let cid = py_strip(&raw).to_owned();
                    if !cid.is_empty() {
                        *seg_id_counts.entry(cid).or_default() += 1;
                    }
                }
            }
        }
    }

    let mut segments_changed = false;
    let mut referenced_segments = Vec::new();
    if let Some(segs) = segments {
        for src in segs {
            let Some(sm) = src.as_object() else {
                referenced_segments.push(src.clone());
                continue;
            };
            let stype = sm.get("type").and_then(Value::as_str).unwrap_or("");
            if stype == "thinking"
                && BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS
                    .iter()
                    .any(|k| sm.contains_key(*k))
            {
                let mut copy = Map::new();
                for (k, v) in sm {
                    if !BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS.contains(&k.as_str()) {
                        copy.insert(k.clone(), v.clone());
                    }
                }
                referenced_segments.push(Value::Object(copy));
                segments_changed = true;
                continue;
            }
            if stype != "tool_use" {
                referenced_segments.push(src.clone());
                continue;
            }
            let raw_cid = sm
                .get("id")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let cid = py_strip(&raw_cid);
            let round_opt = rounds_by_id
                .get(cid)
                .and_then(|&idx| rounds_arr.and_then(|a| a.get(idx)))
                .and_then(Value::as_object);
            let Some(round_map) = round_opt else {
                referenced_segments.push(src.clone());
                continue;
            };
            let round_status = round_map
                .get("status")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            if seg_id_counts.get(cid).copied() != Some(1) || (!completed && round_status != "done")
            {
                referenced_segments.push(src.clone());
                continue;
            }
            if !tool_segment_matches_round(sm, round_map)
                || !segment_result_matches_round(sm.get("result"), round_map)
            {
                referenced_segments.push(src.clone());
                continue;
            }
            let mut referenced = sm.clone();
            referenced.shift_remove("input");
            referenced.insert("result".into(), json!({}));
            referenced.insert("roundRef".into(), Value::String(cid.to_owned()));
            referenced_segments.push(Value::Object(referenced));
            segments_changed = true;
        }
    }

    if !segments_changed && !rounds_c && !api_rounds_c && !trace_c {
        return (stable_projection.clone(), false);
    }
    let mut out = proj.clone();
    if segments_changed {
        out.insert("segments".into(), Value::Array(referenced_segments));
    }
    if rounds_c {
        out.insert("toolRounds".into(), browser_rounds);
    }
    if api_rounds_c {
        out.insert("apiRounds".into(), browser_api_rounds);
    }
    if trace_c {
        out.insert("timingTrace".into(), browser_timing_trace);
    }
    (Value::Object(out), true)
}

fn closed_world_mapping_in_place(value: &mut Value, fields: &[&str]) -> bool {
    let Some(map) = value.as_object_mut() else {
        return false;
    };
    let before = map.len();
    map.retain(|k, _| fields.contains(&k.as_str()));
    map.len() != before
}

fn timing_trace_for_browser_in_place(trace: &mut Value) -> bool {
    let Some(map) = trace.as_object_mut() else {
        return false;
    };
    let keep_spans = map
        .get("spans")
        .and_then(Value::as_array)
        .is_some_and(|spans| {
            spans.iter().any(|s| {
                s.as_object()
                    .and_then(|m| m.get("kind"))
                    .and_then(Value::as_str)
                    == Some("compaction")
            })
        });
    let before = map.len();
    map.retain(|k, _| {
        BROWSER_TIMING_TRACE_FIELDS.contains(&k.as_str()) || (keep_spans && k == "spans")
    });
    map.len() != before
}

fn api_round_usage_for_browser_in_place(usage: &mut Value) -> bool {
    let Some(map) = usage.as_object_mut() else {
        return false;
    };
    let before = map.len();
    map.retain(|k, _| BROWSER_API_ROUND_USAGE_FIELDS.contains(&k.as_str()));
    let mut changed = map.len() != before;
    if let Some(disp) = map.get_mut("_dispatch") {
        changed |= closed_world_mapping_in_place(disp, BROWSER_API_ROUND_DISPATCH_FIELDS);
    }
    changed
}

fn api_rounds_for_browser_in_place(api_rounds: &mut Value) -> bool {
    let Some(arr) = api_rounds.as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for source in arr.iter_mut() {
        let Some(map) = source.as_object_mut() else {
            continue;
        };
        if let Some(wb) = map.get_mut("writeBreakdown") {
            changed |= closed_world_mapping_in_place(wb, BROWSER_API_ROUND_WRITE_BREAKDOWN_FIELDS);
        }
        if let Some(pa) = map.get_mut("promptAdmission") {
            changed |= closed_world_mapping_in_place(pa, BROWSER_API_ROUND_PROMPT_ADMISSION_FIELDS);
        }
        if let Some(usage) = map.get_mut("usage") {
            changed |= api_round_usage_for_browser_in_place(usage);
        }
        let mut remove_cost = false;
        if let Some(Value::Object(cm)) = map.get_mut("cost") {
            let before = cm.len();
            cm.retain(|k, _| BROWSER_API_ROUND_COST_FIELDS.contains(&k.as_str()));
            if cm.len() != before {
                changed = true;
                if cm.is_empty() {
                    remove_cost = true;
                }
            }
        }
        if remove_cost {
            map.shift_remove("cost");
        }
    }
    changed
}

fn trim_tool_round_for_persist_in_place(map: &mut Map<String, Value>) -> bool {
    let mut changed = map.shift_remove("_toolResultPublicationClosed").is_some();
    if map.get("status").and_then(Value::as_str) == Some("done") {
        for k in [
            "_partialOutput",
            "_partialOutputTotalChars",
            "_partialOutputTruncated",
        ] {
            if map.shift_remove(k).is_some() {
                changed = true;
            }
        }
    }
    changed
}

fn tool_rounds_for_browser_in_place(tool_rounds: &mut Value, omit_provider_replay: bool) -> bool {
    if !tool_rounds.is_array() {
        return false;
    }
    let restorable = unique_rounds_by_call_id(Some(tool_rounds));
    let Some(arr) = tool_rounds.as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for (idx, source) in arr.iter_mut().enumerate() {
        let Some(src_map) = source.as_object_mut() else {
            continue;
        };
        let trim_c = trim_tool_round_for_persist_in_place(src_map);
        let raw_cid = src_map
            .get("toolCallId")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let cid = py_strip(&raw_cid);
        let omit_round_replay = omit_provider_replay && restorable.get(cid).copied() == Some(idx);
        let mut private_c = false;
        if omit_round_replay {
            for k in BROWSER_PRIVATE_TOOL_ROUND_FIELDS {
                if src_map.shift_remove(*k).is_some() {
                    private_c = true;
                }
            }
        }
        changed |= trim_c || private_c;
    }
    changed
}

/// Zero-clone in-place counterpart of [`projection_with_reference_tool_segments`].
pub fn projection_with_reference_tool_segments_in_place(
    stable_projection: &mut Value,
    status: &str,
) -> bool {
    if !BROWSER_TERMINAL_TURN_STATUSES.contains(&status) {
        return false;
    }
    let Some(proj) = stable_projection.as_object_mut() else {
        return false;
    };
    let completed = status == "completed";

    let rounds_c = proj
        .get_mut("toolRounds")
        .is_some_and(|r| tool_rounds_for_browser_in_place(r, true));
    let api_rounds_c = proj
        .get_mut("apiRounds")
        .is_some_and(api_rounds_for_browser_in_place);
    let trace_c = proj
        .get_mut("timingTrace")
        .is_some_and(timing_trace_for_browser_in_place);

    let mut segments_changed = false;
    if let Some(slot) = proj.get_mut("segments").filter(|v| v.is_array()) {
        // Temporarily swap out `segments` while preserving its exact slot in `proj`,
        // allowing immutable borrows of `toolRounds` alongside in-place segment mutation.
        let mut segments_val = std::mem::take(slot);
        let rounds_by_id = unique_rounds_by_call_id(proj.get("toolRounds"));
        let rounds_arr = proj.get("toolRounds").and_then(Value::as_array);

        if let Some(segs) = segments_val.as_array_mut() {
            let mut seg_id_counts: HashMap<String, usize> = HashMap::new();
            for seg in segs.iter() {
                if let Some(m) = seg.as_object() {
                    if m.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let raw = m
                            .get("id")
                            .filter(|v| py_truthy(v))
                            .map(py_str)
                            .unwrap_or_default();
                        let cid = py_strip(&raw).to_owned();
                        if !cid.is_empty() {
                            *seg_id_counts.entry(cid).or_default() += 1;
                        }
                    }
                }
            }

            for src in segs.iter_mut() {
                let Some(sm) = src.as_object_mut() else {
                    continue;
                };
                let stype = sm.get("type").and_then(Value::as_str).unwrap_or("");
                if stype == "thinking" {
                    for k in BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS {
                        if sm.shift_remove(*k).is_some() {
                            segments_changed = true;
                        }
                    }
                    continue;
                }
                if stype != "tool_use" {
                    continue;
                }
                let raw_cid = sm
                    .get("id")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default();
                let cid = py_strip(&raw_cid);
                let round_opt = rounds_by_id
                    .get(cid)
                    .and_then(|&idx| rounds_arr.and_then(|a| a.get(idx)))
                    .and_then(Value::as_object);
                let Some(round_map) = round_opt else {
                    continue;
                };
                let round_status = round_map
                    .get("status")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default();
                if seg_id_counts.get(cid).copied() != Some(1)
                    || (!completed && round_status != "done")
                {
                    continue;
                }
                if !tool_segment_matches_round(sm, round_map)
                    || !segment_result_matches_round(sm.get("result"), round_map)
                {
                    continue;
                }
                sm.shift_remove("input");
                sm.insert("result".into(), Value::Object(Map::new()));
                sm.insert("roundRef".into(), Value::String(cid.to_owned()));
                segments_changed = true;
            }
        }
        if let Some(slot) = proj.get_mut("segments") {
            *slot = segments_val;
        }
    }

    segments_changed || rounds_c || api_rounds_c || trace_c
}

// --- Restoring browser evidence ---

// --- Snapshot projection references, shared tool documents, lazy legacy images ---

fn shared_doc_key(encoded: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(encoded.as_bytes())))
}

pub fn turns_with_shared_tool_documents(stable_turns: &Value) -> (Value, Map<String, Value>) {
    let Some(turns) = stable_turns.as_array() else {
        return (stable_turns.clone(), Map::new());
    };
    let mut positions: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut doc_keys: Vec<Option<String>> = Vec::new();
    let mut waiting_by_size: HashMap<usize, (usize, String)> = HashMap::new();
    let mut shared_sizes: HashSet<usize> = HashSet::new();

    'outer: for (t_idx, turn) in turns.iter().enumerate() {
        let Some(tm) = turn.as_object() else {
            continue;
        };
        let status = tm
            .get("status")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if !SHARED_TOOL_DOCUMENT_TURN_STATUSES.contains(&status.as_str()) {
            continue;
        }
        let Some(rounds) = tm
            .get("projection")
            .and_then(Value::as_object)
            .and_then(|p| p.get("toolRounds"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (r_idx, r) in rounds.iter().enumerate() {
            let Some(rm) = r.as_object() else {
                continue;
            };
            if rm.contains_key(SNAPSHOT_DOCUMENT_REFS_FIELD) {
                continue;
            }
            for field in ["toolContent", "results"] {
                let Some(val) = rm.get(field) else {
                    continue;
                };
                let encoded = py_json_dumps(val, true, false, true);
                let size = encoded.len();
                if size < SHARED_TOOL_DOCUMENT_MIN_BYTES {
                    continue;
                }
                let pos = positions.len();
                positions.push((t_idx, r_idx, field));
                doc_keys.push(None);
                if shared_sizes.contains(&size) {
                    doc_keys[pos] = Some(shared_doc_key(&encoded));
                } else if let Some((first_pos, first_enc)) = waiting_by_size.remove(&size) {
                    doc_keys[first_pos] = Some(shared_doc_key(&first_enc));
                    doc_keys[pos] = Some(shared_doc_key(&encoded));
                    shared_sizes.insert(size);
                } else {
                    waiting_by_size.insert(size, (pos, encoded));
                }
                if positions.len() >= SHARED_TOOL_DOCUMENT_MAX_REFERENCES {
                    break 'outer;
                }
            }
        }
    }
    waiting_by_size.clear();

    let mut candidates: Vec<(usize, usize, &'static str, String)> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut samples: HashMap<String, Value> = HashMap::new();
    let mut collisions: HashSet<String> = HashSet::new();

    for ((t_idx, r_idx, field), key_opt) in positions.into_iter().zip(doc_keys) {
        let Some(dk) = key_opt else {
            continue;
        };
        let val = &turns[t_idx]["projection"]["toolRounds"][r_idx][field];
        if let Some(sample) = samples.get(&dk) {
            if !py_eq(sample, val) {
                collisions.insert(dk.clone());
            }
        } else {
            samples.insert(dk.clone(), val.clone());
        }
        *counts.entry(dk.clone()).or_default() += 1;
        candidates.push((t_idx, r_idx, field, dk));
    }

    let mut eligible: HashSet<String> = HashSet::new();
    for (_, _, _, dk) in &candidates {
        if eligible.contains(dk)
            || collisions.contains(dk)
            || counts.get(dk).copied().unwrap_or(0) < 2
        {
            continue;
        }
        if eligible.len() >= SHARED_TOOL_DOCUMENT_MAX_DOCUMENTS {
            break;
        }
        eligible.insert(dk.clone());
    }
    if eligible.is_empty() {
        return (stable_turns.clone(), Map::new());
    }

    let mut refs_by_round: HashMap<(usize, usize), Map<String, Value>> = HashMap::new();
    let mut shared_docs = Map::new();
    for (t_idx, r_idx, field, dk) in candidates {
        if !eligible.contains(&dk) {
            continue;
        }
        refs_by_round
            .entry((t_idx, r_idx))
            .or_default()
            .insert(field.into(), Value::String(dk.clone()));
        if !shared_docs.contains_key(&dk) {
            if let Some(sample) = samples.get(&dk) {
                shared_docs.insert(dk, sample.clone());
            }
        }
    }

    let mut projected_turns = Vec::with_capacity(turns.len());
    for (t_idx, turn) in turns.iter().enumerate() {
        let Some(tm) = turn.as_object() else {
            projected_turns.push(turn.clone());
            continue;
        };
        let Some(proj) = tm.get("projection").and_then(Value::as_object) else {
            projected_turns.push(turn.clone());
            continue;
        };
        let Some(rounds) = proj.get("toolRounds").and_then(Value::as_array) else {
            projected_turns.push(turn.clone());
            continue;
        };
        let mut projected_rounds = Vec::with_capacity(rounds.len());
        let mut changed = false;
        for (r_idx, r) in rounds.iter().enumerate() {
            let Some(field_refs) = refs_by_round.get(&(t_idx, r_idx)) else {
                projected_rounds.push(r.clone());
                continue;
            };
            let Some(rm) = r.as_object() else {
                projected_rounds.push(r.clone());
                continue;
            };
            let mut pr = Map::new();
            for (k, v) in rm {
                if !field_refs.contains_key(k) {
                    pr.insert(k.clone(), v.clone());
                }
            }
            pr.insert(
                SNAPSHOT_DOCUMENT_REFS_FIELD.into(),
                Value::Object(field_refs.clone()),
            );
            projected_rounds.push(Value::Object(pr));
            changed = true;
        }
        if !changed {
            projected_turns.push(turn.clone());
            continue;
        }
        let mut new_proj = proj.clone();
        new_proj.insert("toolRounds".into(), Value::Array(projected_rounds));
        let mut new_turn = tm.clone();
        new_turn.insert("projection".into(), Value::Object(new_proj));
        projected_turns.push(Value::Object(new_turn));
    }
    (Value::Array(projected_turns), shared_docs)
}

/// Zero-clone in-place counterpart of [`turns_with_shared_tool_documents`].
pub fn turns_with_shared_tool_documents_in_place(turns: &mut [Value]) -> Map<String, Value> {
    let mut positions: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut doc_keys: Vec<Option<String>> = Vec::new();
    let mut waiting_by_size: HashMap<usize, (usize, String)> = HashMap::new();
    let mut shared_sizes: HashSet<usize> = HashSet::new();

    'outer: for (t_idx, turn) in turns.iter().enumerate() {
        let Some(tm) = turn.as_object() else {
            continue;
        };
        let status = tm
            .get("status")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if !SHARED_TOOL_DOCUMENT_TURN_STATUSES.contains(&status.as_str()) {
            continue;
        }
        let Some(rounds) = tm
            .get("projection")
            .and_then(Value::as_object)
            .and_then(|p| p.get("toolRounds"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (r_idx, r) in rounds.iter().enumerate() {
            let Some(rm) = r.as_object() else {
                continue;
            };
            if rm.contains_key(SNAPSHOT_DOCUMENT_REFS_FIELD) {
                continue;
            }
            for field in ["toolContent", "results"] {
                let Some(val) = rm.get(field) else {
                    continue;
                };
                // Worst-case JSON expansion for ensure_ascii=false is 6x per byte + 2 quotes.
                if let Value::String(s) = val {
                    if s.len().saturating_mul(6).saturating_add(2) < SHARED_TOOL_DOCUMENT_MIN_BYTES
                    {
                        continue;
                    }
                }
                let encoded = py_json_dumps(val, true, false, true);
                let size = encoded.len();
                if size < SHARED_TOOL_DOCUMENT_MIN_BYTES {
                    continue;
                }
                let pos = positions.len();
                positions.push((t_idx, r_idx, field));
                doc_keys.push(None);
                if shared_sizes.contains(&size) {
                    doc_keys[pos] = Some(shared_doc_key(&encoded));
                } else if let Some((first_pos, first_enc)) = waiting_by_size.remove(&size) {
                    doc_keys[first_pos] = Some(shared_doc_key(&first_enc));
                    doc_keys[pos] = Some(shared_doc_key(&encoded));
                    shared_sizes.insert(size);
                } else {
                    waiting_by_size.insert(size, (pos, encoded));
                }
                if positions.len() >= SHARED_TOOL_DOCUMENT_MAX_REFERENCES {
                    break 'outer;
                }
            }
        }
    }
    waiting_by_size.clear();

    if shared_sizes.is_empty() {
        return Map::new();
    }

    let mut candidates: Vec<(usize, usize, &'static str, String)> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut sample_pos: HashMap<String, (usize, usize, &'static str)> = HashMap::new();
    let mut collisions: HashSet<String> = HashSet::new();

    for ((t_idx, r_idx, field), key_opt) in positions.into_iter().zip(doc_keys) {
        let Some(dk) = key_opt else {
            continue;
        };
        let val = &turns[t_idx]["projection"]["toolRounds"][r_idx][field];
        if let Some(&(st, sr, sf)) = sample_pos.get(&dk) {
            let sample = &turns[st]["projection"]["toolRounds"][sr][sf];
            if !py_eq(sample, val) {
                collisions.insert(dk.clone());
            }
        } else {
            sample_pos.insert(dk.clone(), (t_idx, r_idx, field));
        }
        *counts.entry(dk.clone()).or_default() += 1;
        candidates.push((t_idx, r_idx, field, dk));
    }

    let mut eligible: HashSet<String> = HashSet::new();
    for (_, _, _, dk) in &candidates {
        if eligible.contains(dk)
            || collisions.contains(dk)
            || counts.get(dk).copied().unwrap_or(0) < 2
        {
            continue;
        }
        if eligible.len() >= SHARED_TOOL_DOCUMENT_MAX_DOCUMENTS {
            break;
        }
        eligible.insert(dk.clone());
    }
    if eligible.is_empty() {
        return Map::new();
    }

    let mut refs_by_round: HashMap<(usize, usize), Map<String, Value>> = HashMap::new();
    let mut shared_docs = Map::new();
    for (t_idx, r_idx, field, dk) in candidates {
        if !eligible.contains(&dk) {
            continue;
        }
        if let Some(rm) = turns[t_idx]
            .as_object_mut()
            .and_then(|tm| tm.get_mut("projection"))
            .and_then(Value::as_object_mut)
            .and_then(|p| p.get_mut("toolRounds"))
            .and_then(Value::as_array_mut)
            .and_then(|arr| arr.get_mut(r_idx))
            .and_then(Value::as_object_mut)
        {
            if let Some(removed) = rm.shift_remove(field) {
                if !shared_docs.contains_key(&dk) {
                    shared_docs.insert(dk.clone(), removed);
                }
            }
        }
        refs_by_round
            .entry((t_idx, r_idx))
            .or_default()
            .insert(field.into(), Value::String(dk));
    }

    for ((t_idx, r_idx), field_refs) in refs_by_round {
        if let Some(rm) = turns[t_idx]
            .as_object_mut()
            .and_then(|tm| tm.get_mut("projection"))
            .and_then(Value::as_object_mut)
            .and_then(|p| p.get_mut("toolRounds"))
            .and_then(Value::as_array_mut)
            .and_then(|arr| arr.get_mut(r_idx))
            .and_then(Value::as_object_mut)
        {
            rm.insert(
                SNAPSHOT_DOCUMENT_REFS_FIELD.into(),
                Value::Object(field_refs),
            );
        }
    }

    shared_docs
}

/// Python `urllib.parse.quote(s, safe="")` (keeps `A-Z a-z 0-9 _ . - ~`).
fn url_quote_strict(s: &str) -> String {
    const SAFE_SET: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'_')
        .remove(b'.')
        .remove(b'-')
        .remove(b'~');
    utf8_percent_encode(s, SAFE_SET).to_string()
}

pub fn turns_with_lazy_legacy_images(
    turns: &Value,
    conversation_id: &Value,
    owner_cache_scope: &str,
) -> Value {
    let Some(turn_list) = turns.as_array() else {
        return turns.clone();
    };
    let Some(conv_id) = conversation_id.as_str() else {
        return turns.clone();
    };
    if conv_id.is_empty()
        || conv_id.chars().count() > 256
        || owner_cache_scope.is_empty()
        || owner_cache_scope.chars().count() > 64
    {
        return turns.clone();
    }
    let mut tid_counts: HashMap<&str, usize> = HashMap::new();
    for t in turn_list {
        if let Some(tid) = t
            .as_object()
            .and_then(|m| m.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            *tid_counts.entry(tid).or_default() += 1;
        }
    }
    let encoded_conv = url_quote_strict(conv_id);
    let encoded_scope = url_quote_strict(owner_cache_scope);
    let mut projected_turns = Vec::with_capacity(turn_list.len());
    for turn in turn_list {
        let Some(tm) = turn.as_object() else {
            projected_turns.push(turn.clone());
            continue;
        };
        if tm.get("status").and_then(Value::as_str) != Some("completed") {
            projected_turns.push(turn.clone());
            continue;
        }
        let Some(tid) = tm
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 128)
        else {
            projected_turns.push(turn.clone());
            continue;
        };
        let Some(rev) = tm.get("projectionRevision").and_then(strict_int) else {
            projected_turns.push(turn.clone());
            continue;
        };
        if tid_counts.get(tid).copied() != Some(1) || rev < 1 {
            projected_turns.push(turn.clone());
            continue;
        }
        let Some(proj) = tm.get("projection").and_then(Value::as_object) else {
            projected_turns.push(turn.clone());
            continue;
        };
        let Some(images) = proj.get("images").and_then(Value::as_array) else {
            projected_turns.push(turn.clone());
            continue;
        };
        let mut projected_images = Vec::with_capacity(images.len());
        let mut changed = false;
        let encoded_tid = url_quote_strict(tid);
        for (img_idx, image) in images.iter().enumerate() {
            let uploaded_ref = image
                .as_object()
                .and_then(|m| m.get("url"))
                .map(canonical_image_ref)
                .unwrap_or_default();
            if !uploaded_ref.is_empty() {
                if let Some(im) = image.as_object() {
                    let mut pi = Map::new();
                    for (k, v) in im {
                        if k != "base64" {
                            pi.insert(k.clone(), v.clone());
                        }
                    }
                    pi.insert("url".into(), Value::String(uploaded_ref.clone()));
                    pi.insert("preview".into(), Value::String(uploaded_ref));
                    let pi_val = Value::Object(pi);
                    if !py_eq(&pi_val, image) {
                        changed = true;
                    }
                    projected_images.push(pi_val);
                    continue;
                }
            }
            let desc = if img_idx < MAX_TURN_IMAGES {
                legacy_turn_image_payload_desc(image)
            } else {
                None
            };
            if desc.is_none_or(|d| d.encoded_length < MIN_LAZY_TURN_IMAGE_ENCODED_CHARS) {
                projected_images.push(image.clone());
                continue;
            }
            if let Some(im) = image.as_object() {
                let mut pi = Map::new();
                for (k, v) in im {
                    if k != "base64" {
                        pi.insert(k.clone(), v.clone());
                    }
                }
                pi.insert(
                    "preview".into(),
                    Value::String(format!(
                        "/api/v4/conversations/{encoded_conv}/turns/{encoded_tid}/images/{img_idx}?projectionRevision={rev}&ownerScope={encoded_scope}"
                    )),
                );
                projected_images.push(Value::Object(pi));
                changed = true;
            } else {
                projected_images.push(image.clone());
            }
        }
        if !changed {
            projected_turns.push(turn.clone());
            continue;
        }
        let mut new_proj = proj.clone();
        new_proj.insert("images".into(), Value::Array(projected_images));
        let mut new_turn = tm.clone();
        new_turn.insert("projection".into(), Value::Object(new_proj));
        projected_turns.push(Value::Object(new_turn));
    }
    Value::Array(projected_turns)
}

/// Zero-clone in-place counterpart of [`turns_with_lazy_legacy_images`].
pub fn turns_with_lazy_legacy_images_in_place(
    turns: &mut [Value],
    conversation_id: &str,
    owner_cache_scope: &str,
) {
    if conversation_id.is_empty()
        || conversation_id.chars().count() > 256
        || owner_cache_scope.is_empty()
        || owner_cache_scope.chars().count() > 64
    {
        return;
    }
    let has_any_images = turns.iter().any(|t| {
        t.as_object()
            .and_then(|tm| tm.get("projection"))
            .and_then(Value::as_object)
            .and_then(|p| p.get("images"))
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
    });
    if !has_any_images {
        return;
    }

    let mut tid_counts: HashMap<String, usize> = HashMap::new();
    for t in turns.iter() {
        if let Some(tid) = t
            .as_object()
            .and_then(|m| m.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            *tid_counts.entry(tid.to_owned()).or_default() += 1;
        }
    }
    let encoded_conv = url_quote_strict(conversation_id);
    let encoded_scope = url_quote_strict(owner_cache_scope);
    for turn in turns.iter_mut() {
        let Some(tm) = turn.as_object_mut() else {
            continue;
        };
        if tm.get("status").and_then(Value::as_str) != Some("completed") {
            continue;
        }
        let Some(tid) = tm
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 128)
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(rev) = tm.get("projectionRevision").and_then(strict_int) else {
            continue;
        };
        if tid_counts.get(&tid).copied() != Some(1) || rev < 1 {
            continue;
        }
        let Some(images) = tm
            .get_mut("projection")
            .and_then(Value::as_object_mut)
            .and_then(|p| p.get_mut("images"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        let encoded_tid = url_quote_strict(&tid);
        for (img_idx, image) in images.iter_mut().enumerate() {
            let uploaded_ref = image
                .as_object()
                .and_then(|m| m.get("url"))
                .map(canonical_image_ref)
                .unwrap_or_default();
            if !uploaded_ref.is_empty() {
                if let Some(im) = image.as_object_mut() {
                    im.shift_remove("base64");
                    im.insert("url".into(), Value::String(uploaded_ref.clone()));
                    im.insert("preview".into(), Value::String(uploaded_ref));
                }
                continue;
            }
            let desc = if img_idx < MAX_TURN_IMAGES {
                legacy_turn_image_payload_desc(image)
            } else {
                None
            };
            if desc.is_none_or(|d| d.encoded_length < MIN_LAZY_TURN_IMAGE_ENCODED_CHARS) {
                continue;
            }
            if let Some(im) = image.as_object_mut() {
                im.shift_remove("base64");
                im.insert(
                    "preview".into(),
                    Value::String(format!(
                        "/api/v4/conversations/{encoded_conv}/turns/{encoded_tid}/images/{img_idx}?projectionRevision={rev}&ownerScope={encoded_scope}"
                    )),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_projection_document_whitelists_fields_and_migrates_legacy_shapes() {
        assert_eq!(
            normalize_projection_document(&json!("plain string"), 240, 4000),
            json!({"content": "plain string"})
        );
        assert_eq!(
            normalize_projection_document(&json!(42), 240, 4000),
            json!({"content": ""})
        );

        let raw = json!({
            "turnId": "drop-me",
            "conversationId": "drop-me",
            "provider_id": "anthropic",
            "model": "claude-sonnet-4",
            "text": "hello world",
            "usage": null,
            "unknownSecretField": "must-not-leak",
            "_brainEpic": {"epicId": "ep-1", "stage": "build"},
            "origin": {
                "channel": {"channel": "slack", "thread": "th-9", "eventIds": [101, "102"]},
                "forwardedFrom": {
                    "conversationId": "c-prev", "turnId": "t-prev", "steerId": "s-prev",
                    "instructionId": "i", "questionId": "q", "question": "Continue?",
                    "excerpt": "summary", "unknown": "drop"
                },
            },
            "_fromConv": "c-src",
            "_peerHuman": 1,
            "_autopilotRunId": "run-7",
            "_proactiveTaskId": "sched-3",
            "boardTaskId": "board-5",
            "_translateModel": "gpt-4o-mini",
            "_translateError": "rate limited",
            "_ctx": {"tokens": 4096},
            "_isCompactionSummary": true,
            "_compactions": [{
                "archiveId": "arch-1",
                "convId": "conv-1",
                "trigger": "auto",
                "ts": 1700000000,
                "tokensBefore": 80000,
                "tokensAfter": 12000,
                "msgsBefore": 60,
                "msgsAfter": 10,
                "reductionPct": 85,
                "foldedToolRounds": 14,
            }],
            "_estimatedPromptTokens": 12500,
            "_igResults": [
                {
                    "image_url": "/api/images/1.png",
                    "prompt": "sun",
                    "model": "img-1",
                    "elapsed": "2.5",
                    "file_size": 20480,
                },
                {
                    "ok": false,
                    "prompt": "moon",
                    "model": "img-1",
                    "elapsed": -3.0,
                    "file_size": "not-an-int",
                },
            ],
            "toolRounds": [{"toolCallId": "c1", "results": null}],
            "rolledBack": [
                {"content": ""},
                {"content": "a", "blockId": "rb-1", "attemptId": 1, "at": 10},
                {"thinking": "b", "at": 0},
                {"content": "c", "attemptId": null},
                {"content": "d"},
                {"content": "e"},
            ],
        });

        let norm = normalize_projection_document(&raw, 240, 4000);
        let obj = norm.as_object().unwrap();
        assert!(!obj.contains_key("turnId"));
        assert!(!obj.contains_key("conversationId"));
        assert!(!obj.contains_key("provider_id"));
        assert!(!obj.contains_key("unknownSecretField"));
        assert!(!obj.contains_key("usage"));
        assert_eq!(obj["providerId"], "anthropic");
        assert_eq!(obj["content"], "hello world");
        assert_eq!(
            obj["routeSnapshot"]["contract_version"],
            "tofu.route-snapshot/v2"
        );
        assert_eq!(obj["routeSnapshot"]["legacy"], true);
        assert_eq!(
            obj["routeSnapshot"]["actual_model"]["model_id"],
            "claude-sonnet-4"
        );
        assert_eq!(obj["routeSnapshot"]["preferred_provider_id"], "anthropic");
        assert_eq!(obj["origin"]["blockId"], "origin");
        assert_eq!(obj["origin"]["brain"]["epicId"], "ep-1");
        assert_eq!(obj["origin"]["channel"]["channel"], "slack");
        assert_eq!(obj["origin"]["channel"]["eventIds"], json!(["101", "102"]));
        assert_eq!(
            obj["origin"]["forwardedFrom"],
            json!({
                "conversationId": "c-prev", "turnId": "t-prev", "steerId": "s-prev",
                "instructionId": "i", "questionId": "q", "question": "Continue?",
                "excerpt": "summary"
            })
        );
        assert_eq!(obj["origin"]["sourceConversationId"], "c-src");
        assert_eq!(obj["origin"]["peerHuman"], true);
        assert_eq!(obj["origin"]["autopilotRunId"], "run-7");
        assert_eq!(obj["origin"]["boardTaskId"], "board-5");
        assert_eq!(obj["origin"]["scheduledTaskId"], "sched-3");
        assert_eq!(obj["translation"]["status"], "failed");
        assert_eq!(obj["translation"]["error"], "rate limited");
        assert_eq!(obj["contextSnapshot"]["blockId"], "turn-context");
        assert_eq!(obj["contextSnapshot"]["snapshot"]["tokens"], 4096);
        assert_eq!(obj["compaction"]["archiveId"], "arch-1");
        assert_eq!(obj["compaction"]["reductionPercent"], 85);
        assert_eq!(obj["compaction"]["estimatedPromptTokens"], 12500);
        assert_eq!(obj["imageGeneration"]["mode"], "batch");
        assert_eq!(obj["imageGeneration"]["status"], "completed");
        assert_eq!(obj["imageGeneration"]["results"][0]["ok"], true);
        assert_eq!(obj["imageGeneration"]["results"][0]["elapsedSeconds"], 2.5);
        assert_eq!(obj["imageGeneration"]["results"][0]["fileSize"], 20480);
        assert_eq!(obj["imageGeneration"]["results"][1]["elapsedSeconds"], 0.0);
        assert!(obj["imageGeneration"]["results"][1]
            .get("fileSize")
            .is_none());
        assert!(obj["toolRounds"][0].get("results").is_none());
        let rb = obj["rolledBack"].as_array().unwrap();
        assert_eq!(rb.len(), ROLLED_BACK_MAX_ENTRIES);
        assert_eq!(rb[0]["thinking"], "b");
        assert!(rb[0].get("at").is_none());
        assert_eq!(rb[3]["content"], "e");
    }

    #[test]
    fn normalize_translation_and_image_generation_status_precedence() {
        let skipped = normalize_projection_document(
            &json!({"_translateSkippedReason": "same-language", "_translateDone": true}),
            240,
            4000,
        );
        assert_eq!(skipped["translation"]["status"], "skipped");

        let pending =
            normalize_projection_document(&json!({"_translateTaskId": "tr-1"}), 240, 4000);
        assert_eq!(pending["translation"]["status"], "pending");

        let implicit_done =
            normalize_projection_document(&json!({"translatedContent": "bonjour"}), 240, 4000);
        assert_eq!(implicit_done["translation"]["status"], "completed");

        let edit_failed = normalize_projection_document(
            &json!({
                "_isImageEdit": true,
                "_igResult": {"ok": false, "prompt": "crop", "model": "edit-v1"},
                "_igError": "policy blocked"
            }),
            240,
            4000,
        );
        assert_eq!(edit_failed["imageGeneration"]["mode"], "edit");
        assert_eq!(edit_failed["imageGeneration"]["status"], "failed");
        assert_eq!(edit_failed["imageGeneration"]["error"], "policy blocked");

        let batch_pending =
            normalize_projection_document(&json!({"_igBatchPending": true}), 240, 4000);
        assert_eq!(batch_pending["imageGeneration"]["status"], "running");
    }

    #[test]
    fn stable_segments_prepare_handles_assemble_live_append_merge_notes_and_done() {
        // 1) Missing segments -> assemble with sorted reservedIds from sidecars and synthesized fileChanges
        let assemble_out = stable_segments_prepare(
            &json!({
                "content": "hello",
                "modifiedFileList": ["a.rs", "b.rs"],
                "modifiedFiles": 1,
                "images": [{"url": "/api/images/a.png"}],
                "_inboxInjects": [{"round": 1}, {"round": 1}],
                "rolledBack": [{"content": "old"}, {"content": "old2"}],
                "provenance": {"source": "api"},
            }),
            "assistant",
            "completed",
            false,
        );
        assert_eq!(assemble_out["action"], "assemble");
        let reserved: Vec<&str> = assemble_out["reservedIds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(reserved.contains(&"attachments"));
        assert!(reserved.contains(&"file-changes"));
        assert!(reserved.contains(&"provenance"));
        assert!(reserved.contains(&"injection:inbox:round-1"));
        assert!(reserved.contains(&"injection:inbox:round-1~2"));
        assert!(reserved.contains(&"rolled-back"));
        assert!(reserved.contains(&"rolled-back~2"));
        assert_eq!(assemble_out["projection"]["fileChanges"]["count"], 2);
        assert_eq!(
            assemble_out["projection"]["fileChanges"]["state"],
            "applied"
        );

        // 2) Running turn with missing tool round -> append_missing_live
        let live_missing = stable_segments_prepare(
            &json!({
                "content": "working...",
                "segments": [
                    {"type": "tool_use", "id": "call-1", "name": "read_file", "result": {"content": "ok", "status": "done"}}
                ],
                "toolRounds": [
                    {"toolCallId": "call-1", "toolName": "read_file"},
                    {"toolCallId": "call-2", "toolName": "write_file"},
                ],
            }),
            "assistant",
            "running",
            false,
        );
        assert_eq!(live_missing["action"], "append_missing_live");
        assert_eq!(live_missing["missingRoundPositions"], json!([1]));

        // 2b) Malformed tool_use segment (missing result object) -> forces assemble
        let malformed_seg = stable_segments_prepare(
            &json!({
                "content": "working...",
                "segments": [
                    {"type": "tool_use", "id": "call-1", "name": "read_file"}
                ],
            }),
            "assistant",
            "running",
            false,
        );
        assert_eq!(malformed_seg["action"], "assemble");

        // 3) Completed turn with missing tool round -> forces assemble
        let completed_missing = stable_segments_prepare(
            &json!({
                "content": "done",
                "segments": [
                    {"type": "tool_use", "id": "call-1", "name": "read_file", "result": {"content": "ok", "status": "done"}}
                ],
                "toolRounds": [
                    {"toolCallId": "call-1", "toolName": "read_file"},
                    {"toolCallId": "call-2", "toolName": "write_file"},
                ],
            }),
            "assistant",
            "completed",
            false,
        );
        assert_eq!(completed_missing["action"], "assemble");

        // 4) has_injected_notes -> merge_notes
        let merge_notes = stable_segments_prepare(
            &json!({
                "content": "answer",
                "segments": [
                    {"type": "text", "text": "answer", "terminal": true, "deliverable": true}
                ],
            }),
            "assistant",
            "completed",
            true,
        );
        assert_eq!(merge_notes["action"], "merge_notes");

        // 5) Done path: deduplicates duplicate system_note blockIds, inserts terminal thinking before terminal text,
        //    marks resumable on interrupted turns, and deduplicates colliding blockIds against reserved sidecars.
        let done_out = stable_segments_prepare(
            &json!({
                "content": "partial answer",
                "thinking": "step by step",
                "provenance": {"blockId": "dup-id"},
                "segments": [
                    {"type": "system_note", "blockId": "note-1", "kind": "session-context", "text": "ctx"},
                    {"type": "system_note", "blockId": "note-1", "kind": "session-context", "text": "ctx"},
                    {"type": "text", "blockId": "dup-id", "text": "preface"},
                ],
            }),
            "assistant",
            "interrupted",
            false,
        );
        assert_eq!(done_out["action"], "done");
        let segs = done_out["projection"]["segments"].as_array().unwrap();
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[0]["blockId"], "note-1");
        assert_eq!(segs[1]["blockId"], "dup-id~2");
        assert_eq!(segs[2]["type"], "thinking");
        assert_eq!(segs[2]["terminal"], true);
        assert_eq!(segs[2]["text"], "step by step");
        assert_eq!(segs[3]["type"], "text");
        assert_eq!(segs[3]["terminal"], true);
        assert_eq!(segs[3]["resumable"], true);
    }

    #[test]
    fn stable_segments_finalize_syncs_compacted_tool_results_and_drops_live_terminal_mirror() {
        let proj = json!({
            "content": "Streaming narrative",
            "toolRounds": [{
                "toolCallId": "call-1",
                "toolName": "read_file",
                "toolArgs": {"path": "a.rs"},
                "toolContent": "[compacted output]",
                "status": "done",
                "compactionLayer": "L1",
            }],
        });
        let segs = json!([
            {
                "type": "tool_use",
                "id": "call-1",
                "name": "read_file",
                "input": {"path": "a.rs"},
                "result": {"content": "huge raw output", "status": "running"},
            },
            {
                "type": "text",
                "text": "Streaming narrative",
            },
            {
                "type": "text",
                "text": "Streaming narrative",
                "terminal": true,
                "deliverable": true,
            },
        ]);

        let finalized = stable_segments_finalize(&proj, &segs, "assistant", "running", &[], true);
        let out_segs = finalized["segments"].as_array().unwrap();
        // Narrated live terminal mirror was dropped; tool result was synced from compacted L1 round.
        assert_eq!(out_segs.len(), 2);
        assert_eq!(out_segs[0]["result"]["content"], "[compacted output]");
        assert_eq!(out_segs[0]["result"]["status"], "done");
        assert_eq!(out_segs[1]["text"], "Streaming narrative");
        assert!(out_segs[1].get("terminal").is_none());
    }

    #[test]
    fn turn_without_provider_replay_strips_private_fields_and_reports_noop() {
        let clean = json!({
            "turnId": "t1",
            "projection": {
                "toolRounds": [{"toolCallId": "c1", "toolName": "ls"}],
                "segments": [{"type": "thinking", "text": "hmm"}],
            }
        });
        let (unchanged, did_change) = turn_without_provider_replay(&clean);
        assert!(!did_change);
        assert_eq!(unchanged, clean);

        let dirty = json!({
            "turnId": "t2",
            "projection": {
                "toolRounds": [{
                    "toolCallId": "c1",
                    "toolName": "ls",
                    "_responsesItems": [{"type": "x"}],
                    "_responses_items": [{"type": "x2"}],
                    "_anthropicContentBlocks": [{"type": "y"}],
                    "_anthropic_content_blocks": [{"type": "y2"}],
                    "thinkingSignature": "sig-round",
                }],
                "segments": [{
                    "type": "thinking",
                    "text": "deep thought",
                    "signature": "sig-seg",
                }],
            }
        });
        let (stripped, changed) = turn_without_provider_replay(&dirty);
        assert!(changed);
        let r0 = &stripped["projection"]["toolRounds"][0];
        assert!(r0.get("_responsesItems").is_none());
        assert!(r0.get("_responses_items").is_none());
        assert!(r0.get("_anthropicContentBlocks").is_none());
        assert!(r0.get("_anthropic_content_blocks").is_none());
        assert!(r0.get("thinkingSignature").is_none());
        assert_eq!(r0["toolName"], "ls");
        assert!(stripped["projection"]["segments"][0]
            .get("signature")
            .is_none());
    }

    #[test]
    fn projection_with_reference_tool_segments_enforces_terminal_guard_and_closed_world_views() {
        let base_proj = json!({
            "timingTrace": {
                "version": 1,
                "totalMs": 420,
                "internalDebug": "drop",
                "spans": [{"kind": "llm", "ms": 420}],
            },
            "apiRounds": [{
                "round": 1,
                "usage": {
                    "input_tokens": 100,
                    "stream_elapsed_ms": 1250,
                    "ttft_ms": 400,
                    "secret_field": 999,
                    "_dispatch": {"key": "k1", "model": "m1", "api_key_raw": "secret"},
                },
                "writeBreakdown": {"write": 50, "debugOnly": 1},
                "promptAdmission": {"action": "allow", "extra": true},
                "cost": {"costCny": 0.12, "costUsd": 0.02},
            }],
            "toolRounds": [
                {
                    "toolCallId": "call-ok",
                    "toolName": "read_file",
                    "toolArgs": {"path": "x.rs"},
                    "toolContent": "fn main() {}",
                    "status": "done",
                    "thinkingSignature": "strip-me",
                },
                {
                    "toolCallId": "call-mismatch",
                    "toolName": "read_file",
                    "toolArgs": {"path": "y.rs"},
                    "toolContent": "content-y",
                    "status": "done",
                },
            ],
            "segments": [
                {"type": "thinking", "text": "plan", "signature": "secret-sig"},
                {
                    "type": "tool_use",
                    "id": "call-ok",
                    "name": "read_file",
                    "input": {"path": "x.rs"},
                    "result": {"content": "fn main() {}", "status": "done"},
                },
                {
                    "type": "tool_use",
                    "id": "call-mismatch",
                    "name": "read_file",
                    "input": {"path": "different.rs"},
                    "result": {"content": "content-y", "status": "done"},
                },
            ],
        });

        // Non-terminal status is a no-op
        let (running_out, running_changed) =
            projection_with_reference_tool_segments(&base_proj, "running");
        assert!(!running_changed);
        assert_eq!(running_out, base_proj);

        // Completed status applies closed-world browser projection & roundRef substitution
        let (browser, changed) = projection_with_reference_tool_segments(&base_proj, "completed");
        assert!(changed);
        assert!(browser["timingTrace"].get("internalDebug").is_none());
        assert!(browser["timingTrace"].get("spans").is_none());
        assert_eq!(browser["apiRounds"][0]["usage"]["input_tokens"], 100);
        assert_eq!(browser["apiRounds"][0]["usage"]["stream_elapsed_ms"], 1250);
        assert_eq!(browser["apiRounds"][0]["usage"]["ttft_ms"], 400);
        assert!(browser["apiRounds"][0]["usage"]
            .get("secret_field")
            .is_none());
        assert!(browser["apiRounds"][0]["usage"]["_dispatch"]
            .get("api_key_raw")
            .is_none());
        assert!(browser["apiRounds"][0]["writeBreakdown"]
            .get("debugOnly")
            .is_none());
        assert!(browser["apiRounds"][0]["promptAdmission"]
            .get("extra")
            .is_none());
        assert_eq!(browser["apiRounds"][0]["cost"], json!({"costCny": 0.12}));
        assert!(browser["toolRounds"][0].get("thinkingSignature").is_none());
        assert!(browser["segments"][0].get("signature").is_none());
        // Matching tool_use converted to roundRef with input removed and empty result
        assert_eq!(browser["segments"][1]["roundRef"], "call-ok");
        assert!(browser["segments"][1].get("input").is_none());
        assert_eq!(browser["segments"][1]["result"], json!({}));
        // Mismatched tool_use stays inline without roundRef
        assert!(browser["segments"][2].get("roundRef").is_none());
        assert_eq!(browser["segments"][2]["input"]["path"], "different.rs");

        // Timing trace keeps spans when a compaction span is present
        let with_compaction_span = json!({
            "timingTrace": {
                "version": 1,
                "extra": "drop",
                "spans": [{"kind": "compaction", "ms": 80}],
            }
        });
        let (comp_browser, comp_changed) =
            projection_with_reference_tool_segments(&with_compaction_span, "completed");
        assert!(comp_changed);
        assert_eq!(
            comp_browser["timingTrace"]["spans"][0]["kind"],
            "compaction"
        );
        assert!(comp_browser["timingTrace"].get("extra").is_none());

        // Cross-attempt resumed timing trace keeps coverageReason for browser timing presentation
        let resumed_trace = json!({
            "timingTrace": {
                "version": 1,
                "taskId": "conversation-attempt:att-5",
                "running": false,
                "tEnd": 1_798_084_183_947_i64,
                "totalMs": 4_040_429,
                "clockSource": "mixed",
                "coverage": "partial",
                "coverageReason": "clock-domain-change",
                "internalDebug": true,
            }
        });
        let (resumed_browser, resumed_changed) =
            projection_with_reference_tool_segments(&resumed_trace, "completed");
        assert!(resumed_changed);
        assert_eq!(
            resumed_browser["timingTrace"]["coverageReason"],
            "clock-domain-change"
        );
        assert_eq!(resumed_browser["timingTrace"]["clockSource"], "mixed");
        assert_eq!(resumed_browser["timingTrace"]["totalMs"], 4_040_429);
        assert!(resumed_browser["timingTrace"]
            .get("internalDebug")
            .is_none());
    }

    #[test]
    fn turns_with_shared_tool_documents_deduplicates_large_repeated_payloads_only() {
        let large_doc = "L".repeat(SHARED_TOOL_DOCUMENT_MIN_BYTES + 64);
        let small_doc = "S".repeat(64);
        let turns = json!([
            {
                "status": "completed",
                "projection": {
                    "toolRounds": [
                        {"toolCallId": "c1", "toolContent": large_doc, "toolArgs": {"a": small_doc}},
                    ]
                }
            },
            {
                "status": "completed",
                "projection": {
                    "toolRounds": [
                        {"toolCallId": "c2", "toolContent": large_doc, "toolArgs": {"a": small_doc}},
                    ]
                }
            },
            {
                "status": "draft",
                "projection": {
                    "toolRounds": [
                        {"toolCallId": "c3", "toolContent": large_doc},
                    ]
                }
            },
        ]);

        let (projected, shared_docs) = turns_with_shared_tool_documents(&turns);
        assert_eq!(shared_docs.len(), 1);
        let (doc_key, doc_val) = shared_docs.iter().next().unwrap();
        assert!(doc_key.starts_with("sha256:"));
        assert_eq!(doc_val.as_str(), Some(large_doc.as_str()));

        let r0 = &projected[0]["projection"]["toolRounds"][0];
        let r1 = &projected[1]["projection"]["toolRounds"][0];
        let r2 = &projected[2]["projection"]["toolRounds"][0];
        assert!(r0.get("toolContent").is_none());
        assert_eq!(
            r0[SNAPSHOT_DOCUMENT_REFS_FIELD]["toolContent"],
            doc_key.as_str()
        );
        assert_eq!(
            r1[SNAPSHOT_DOCUMENT_REFS_FIELD]["toolContent"],
            doc_key.as_str()
        );
        // Small payloads remain inline
        assert_eq!(r0["toolArgs"]["a"], small_doc);
        // Non-eligible status turn is untouched
        assert_eq!(r2["toolContent"], large_doc);
    }

    #[test]
    fn turns_with_lazy_legacy_images_rewrites_uploaded_and_large_base64_safely() {
        let large_b64 = "A".repeat(MIN_LAZY_TURN_IMAGE_ENCODED_CHARS + 16);
        let small_b64 = "B".repeat(32);
        let turns = json!([
            {
                "turnId": "turn/1",
                "status": "completed",
                "projectionRevision": 3,
                "projection": {
                    "images": [
                        {"url": "/api/images/uploaded.png", "base64": large_b64},
                        {"base64": large_b64, "mimeType": "image/png"},
                        {"base64": small_b64, "mimeType": "image/png"},
                    ]
                }
            },
            {
                "turnId": "dup",
                "status": "completed",
                "projectionRevision": 2,
                "projection": {"images": [{"base64": large_b64}]}
            },
            {
                "turnId": "dup",
                "status": "completed",
                "projectionRevision": 2,
                "projection": {"images": [{"base64": large_b64}]}
            },
            {
                "turnId": "running-turn",
                "status": "running",
                "projectionRevision": 2,
                "projection": {"images": [{"base64": large_b64}]}
            },
        ]);

        let out = turns_with_lazy_legacy_images(&turns, &json!("conv/a b"), "owner:1");
        let imgs = out[0]["projection"]["images"].as_array().unwrap();
        // Uploaded image drops base64 and mirrors url into preview
        assert!(imgs[0].get("base64").is_none());
        assert_eq!(imgs[0]["url"], "/api/images/uploaded.png");
        assert_eq!(imgs[0]["preview"], "/api/images/uploaded.png");
        // Large legacy base64 becomes strict-URL-encoded lazy endpoint without base64
        assert!(imgs[1].get("base64").is_none());
        assert_eq!(
            imgs[1]["preview"],
            "/api/v4/conversations/conv%2Fa%20b/turns/turn%2F1/images/1?projectionRevision=3&ownerScope=owner%3A1"
        );
        // Small legacy base64 stays inline
        assert_eq!(imgs[2]["base64"], small_b64);
        // Duplicate turnId and running turn remain untouched
        assert_eq!(out[1]["projection"]["images"][0]["base64"], large_b64);
        assert_eq!(out[3]["projection"]["images"][0]["base64"], large_b64);
    }

    #[test]
    fn in_place_projection_variants_match_allocating_counterparts_byte_for_byte() {
        let large_doc = "repeated-payload-content-0123456789\n".repeat(60);
        let large_b64 = "A".repeat(MIN_LAZY_TURN_IMAGE_ENCODED_CHARS + 32);
        let turns_fixture = json!([
            {
                "turnId": "t-1",
                "status": "completed",
                "projectionRevision": 5,
                "projection": {
                    "segments": [
                        {"type": "thinking", "blockId": "think:1", "text": "reason", "signature": "priv-sig"},
                        {
                            "type": "tool_use",
                            "id": "call-1",
                            "blockId": "tool:call-1",
                            "name": "read_files",
                            "input": {"path": "a.rs"},
                            "result": {"content": large_doc, "status": "done", "ok": true}
                        },
                        {"type": "text", "blockId": "text:terminal", "text": "done"}
                    ],
                    "toolRounds": [
                        {
                            "toolName": "read_files",
                            "toolCallId": "call-1",
                            "status": "done",
                            "toolArgs": {"path": "a.rs"},
                            "toolContent": large_doc,
                            "result": {"content": large_doc, "ok": true},
                            "_toolResultPublicationClosed": true,
                            "_partialOutput": "part",
                            "thinkingSignature": "sig-1",
                            "_responsesItems": [{"x": 1}]
                        }
                    ],
                    "apiRounds": [
                        {
                            "model": "claude-sonnet-4-5",
                            "usage": {"input_tokens": 100, "extra": 1, "_dispatch": {"key": "k", "secret": "s"}},
                            "writeBreakdown": {"write": 10, "drop": 2},
                            "promptAdmission": {"action": "ok", "drop": 3},
                            "cost": {"costUsd": 0.1, "costCny": 0.72}
                        },
                        {
                            "model": "claude-sonnet-4-5",
                            "cost": {"onlyPrivate": 1}
                        }
                    ],
                    "timingTrace": {
                        "totalMs": 420,
                        "extraDrop": true,
                        "spans": [{"kind": "llm", "ms": 400}]
                    },
                    "images": [
                        {"url": "/api/images/u.png", "base64": large_b64},
                        {"base64": large_b64, "mimeType": "image/png"}
                    ]
                }
            },
            {
                "turnId": "t-2",
                "status": "completed",
                "projectionRevision": 6,
                "projection": {
                    "segments": [
                        {
                            "type": "tool_use",
                            "id": "call-2",
                            "blockId": "tool:call-2",
                            "name": "read_files",
                            "input": {"path": "b.rs"},
                            "result": {"content": large_doc, "status": "done", "ok": true}
                        }
                    ],
                    "toolRounds": [
                        {
                            "toolName": "read_files",
                            "toolCallId": "call-2",
                            "status": "done",
                            "toolArgs": {"path": "b.rs"},
                            "toolContent": large_doc,
                            "result": {"content": large_doc, "ok": true}
                        }
                    ]
                }
            },
            {
                "turnId": "t-live",
                "status": "running",
                "projectionRevision": 7,
                "projection": {
                    "segments": [
                        {"type": "thinking", "blockId": "think:live", "text": "live", "signature": "sig-live"}
                    ],
                    "toolRounds": [
                        {
                            "toolName": "read_files",
                            "toolCallId": "call-live",
                            "status": "running",
                            "thinkingSignature": "sig-live",
                            "_anthropicContentBlocks": [1]
                        }
                    ]
                }
            }
        ]);

        // Reference allocating pipeline
        let mut expected_turns = turns_fixture.as_array().unwrap().clone();
        for turn in &mut expected_turns {
            let status = turn["status"].as_str().unwrap_or_default().to_owned();
            let (proj, changed) =
                projection_with_reference_tool_segments(&turn["projection"], &status);
            if changed {
                turn["projection"] = proj;
            }
            let (pub_turn, r_changed) = turn_without_provider_replay(turn);
            if r_changed {
                *turn = pub_turn;
            }
        }
        let expected_after_imgs = turns_with_lazy_legacy_images(
            &Value::Array(expected_turns),
            &json!("conv/1"),
            "scope:1",
        );
        let (expected_final, expected_docs) =
            turns_with_shared_tool_documents(&expected_after_imgs);

        // In-place zero-clone pipeline
        let mut actual_turns = turns_fixture.as_array().unwrap().clone();
        for turn in &mut actual_turns {
            let status = turn["status"].as_str().unwrap_or_default().to_owned();
            if let Some(proj) = turn.as_object_mut().and_then(|t| t.get_mut("projection")) {
                projection_with_reference_tool_segments_in_place(proj, &status);
            }
            turn_without_provider_replay_in_place(turn);
        }
        turns_with_lazy_legacy_images_in_place(&mut actual_turns, "conv/1", "scope:1");
        let actual_docs = turns_with_shared_tool_documents_in_place(&mut actual_turns);

        assert_eq!(
            serde_json::to_string(&Value::Array(actual_turns)).unwrap(),
            serde_json::to_string(&expected_final).unwrap()
        );
        assert_eq!(
            serde_json::to_string(&Value::Object(actual_docs)).unwrap(),
            serde_json::to_string(&Value::Object(expected_docs)).unwrap()
        );
    }

    #[test]
    fn synthetic_ledger_compaction_archive_id_is_not_exposed_as_real() {
        for archive_id in [
            "ledger-synthetic:conv:sync:attempt:1",
            "ledger-synthetic:conv:overflow:2:attempt",
            "ledger-sync:conv:attempt:1",
            "ledger-overflow:conv:2:attempt",
        ] {
            let normalized = normalize_projection_document(
                &json!({
                    "content": "compacted",
                    "compaction": {"blockId": "compaction", "trigger": "reactive"},
                    "_compactions": [{"archiveId": archive_id, "trigger": "reactive"}],
                }),
                240,
                4000,
            );
            assert!(
                normalized["compaction"].get("archiveId").is_none(),
                "synthetic archive {archive_id:?} leaked into compaction: {}",
                normalized["compaction"]
            );
        }
        let normalized = normalize_projection_document(
            &json!({
                "content": "compacted",
                "compaction": {"blockId": "compaction", "archiveId": "arch-real", "trigger": "reactive"},
            }),
            240,
            4000,
        );
        assert_eq!(normalized["compaction"]["archiveId"], json!("arch-real"));
    }
}
