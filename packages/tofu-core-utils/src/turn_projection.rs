//! Pure-Rust ports of `packages/tofu-core-utils/src/turn_projection.rs` and `packages/tofu-core-utils/src/turn_projection.rs`.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, CoreResult};
use crate::pycompat::{
    canonical_image_ref, execution_identity, execution_llm_round, is_synthetic_inbox_round,
    legacy_route_snapshot, py_eq, py_json_dumps, py_str, py_strip, py_truthy, strict_int,
    trim_tool_round_for_persist,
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
    "usageRecovery",
    "activityTimeline",
    "timingTrace",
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
const ORIGIN_FIELDS: &[&str] = &[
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
const FORWARDED_FROM_FIELDS: &[&str] = &[
    "conversationId",
    "turnId",
    "steerId",
    "instructionId",
    "questionId",
    "question",
    "excerpt",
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
    let mut origin = copy_named_mapping(projection.get("origin"), ORIGIN_FIELDS);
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
    let forwarded = copy_named_mapping(raw_fwd.as_ref(), FORWARDED_FROM_FIELDS);
    if forwarded.contains_key("conversationId")
        && forwarded.contains_key("turnId")
        && forwarded
            .values()
            .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        origin.insert("forwardedFrom".into(), Value::Object(forwarded));
    }

    let mut initiator = origin
        .get("initiator")
        .and_then(Value::as_str)
        .filter(|s| VALID_INITIATORS.contains(s))
        .map(str::to_owned);
    if initiator.is_none() {
        initiator = Some(legacy_initiator(projection));
    }
    let initiator = initiator.unwrap();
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

pub fn build_turn_ctx_snapshot(task_config: &Map<String, Value>) -> Option<Value> {
    let mut tools = Vec::new();
    let search_mode = task_config
        .get("searchMode")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "off".to_owned());
    if search_mode != "off" {
        tools.push(json!({
            "label": if search_mode == "single" { "Search" } else { "Search \u{00d7}N" },
            "tone": "search",
        }));
    }
    for (key, label, tone) in [
        ("fetchEnabled", "Fetch", "net"),
        ("codeExecEnabled", "Code Exec", "code"),
        ("memoryEnabled", "Memory", "ai"),
        ("imageGenEnabled", "Image Gen", "ai"),
        ("autoTranslate", "Translate", "ai"),
    ] {
        if task_config.get(key).is_some_and(py_truthy) {
            tools.push(json!({"label": label, "tone": tone}));
        }
    }
    let mut roots = Vec::new();
    let project_path = task_config
        .get("projectPath")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if !project_path.is_empty() {
        let parts: Vec<&str> = project_path.split('/').filter(|p| !p.is_empty()).collect();
        let short = if parts.len() > 2 {
            parts[parts.len() - 2..].join("/")
        } else {
            project_path.clone()
        };
        let ro = task_config
            .get("readOnlyPaths")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|v| v.as_str() == Some(project_path.as_str()))
            });
        roots.push(json!({"short": short, "path": project_path, "ro": ro}));
    }
    let model = task_config
        .get("model")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if tools.is_empty() && roots.is_empty() && model.is_empty() {
        return None;
    }
    Some(json!({
        "roots": roots,
        "tools": tools,
        "modes": [],
        "model": model,
        "depth": "",
    }))
}

pub fn with_turn_context_snapshot(projection: &Value, config: &Value) -> (Value, bool) {
    let Some(proj_map) = projection.as_object() else {
        return (projection.clone(), false);
    };
    if normalize_context(proj_map).is_some() {
        return (projection.clone(), false);
    }
    let empty = Map::new();
    let cfg_map = config.as_object().unwrap_or(&empty);
    let Some(snapshot) = build_turn_ctx_snapshot(cfg_map) else {
        return (projection.clone(), false);
    };
    let mut out = proj_map.clone();
    out.insert(
        "contextSnapshot".into(),
        json!({"blockId": "turn-context", "snapshot": snapshot}),
    );
    (Value::Object(out), true)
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
        if let Some(v) = val {
            if !v.is_null() && v.as_str() != Some("") {
                compaction.insert(key.into(), Value::String(py_str(v)));
            }
        }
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

pub fn projection_translation_state(raw: &Value) -> Value {
    if let Some(s) = raw.as_str() {
        return json!({"content": s});
    }
    let Some(map) = raw.as_object() else {
        return json!({"content": ""});
    };
    let mut state = Map::new();
    if let Some(c) = map.get("content") {
        state.insert("content".into(), c.clone());
    } else {
        let t = map
            .get("text")
            .filter(|v| py_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        state.insert("content".into(), t);
    }
    if let Some(tr) = normalize_translation(map) {
        state.insert("translation".into(), tr);
    } else if let Some(tr) = map.get("translation") {
        state.insert("translation".into(), tr.clone());
    }
    Value::Object(state)
}

pub fn normalize_projection_document(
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

pub fn is_text_projection_patch(patch: &Value) -> bool {
    let Some(map) = patch.as_object() else {
        return false;
    };
    if map.get("version").and_then(strict_int) != Some(PROJECTION_PATCH_VERSION) {
        return false;
    }
    let Some(Value::Array(operations)) = map.get("operations") else {
        return false;
    };
    if operations.len() > 2 {
        return false;
    }
    let mut fields: Vec<&str> = Vec::new();
    for op in operations {
        let Some(op_map) = op.as_object() else {
            return false;
        };
        let Some(Value::Array(path)) = op_map.get("path") else {
            return false;
        };
        if path.len() != 1 {
            return false;
        }
        let Some(field) = path[0].as_str() else {
            return false;
        };
        if !matches!(field, "content" | "thinking")
            || fields.contains(&field)
            || !matches!(
                op_map.get("op").and_then(Value::as_str),
                Some("set" | "append_text")
            )
            || !op_map.get("value").is_some_and(Value::is_string)
        {
            return false;
        }
        fields.push(field);
    }
    true
}

fn unaligned_items(before: &[Value], after: &[Value], offset: usize) -> usize {
    let overlap = (before.len() - offset).min(after.len());
    let changed = (0..overlap)
        .filter(|&i| !py_eq(&before[offset + i], &after[i]))
        .count();
    changed + after.len() - overlap
}

fn evicted_run(before: &[Value], after: &[Value]) -> (usize, usize) {
    let shared = before.len().min(after.len());
    let start = (0..shared)
        .find(|&i| !py_eq(&before[i], &after[i]))
        .unwrap_or(shared);
    if start == shared {
        return (start, 0);
    }
    let evicted = (1..before.len() - start)
        .find(|&offset| py_eq(&before[start + offset], &after[start]))
        .unwrap_or(0);
    if evicted == 0 {
        return (start, 0);
    }
    let b = &before[start..];
    let a = &after[start..];
    let shifted = evicted + unaligned_items(b, a, evicted);
    (
        start,
        if shifted < unaligned_items(b, a, 0) {
            evicted
        } else {
            0
        },
    )
}

fn diff_value(before: &Value, after: &Value, path: &mut Vec<Value>, ops: &mut Vec<Value>) {
    if py_eq(before, after) {
        return;
    }
    match (before, after) {
        (Value::String(old), Value::String(new)) => {
            if let Some(suffix) = new.strip_prefix(old.as_str()) {
                if !suffix.is_empty() {
                    ops.push(json!({"op": "append_text", "path": path.clone(), "value": suffix}));
                }
                return;
            }
            ops.push(json!({"op": "set", "path": path.clone(), "value": new}));
        }
        (Value::Object(old), Value::Object(new)) => {
            let mut removed: Vec<&String> = old.keys().filter(|k| !new.contains_key(*k)).collect();
            removed.sort();
            for key in removed {
                let mut child = path.clone();
                child.push(Value::String(key.clone()));
                ops.push(json!({"op": "remove", "path": child}));
            }
            let mut added: Vec<&String> = new.keys().filter(|k| !old.contains_key(*k)).collect();
            added.sort();
            for key in added {
                let mut child = path.clone();
                child.push(Value::String(key.clone()));
                ops.push(json!({"op": "set", "path": child, "value": new[key]}));
            }
            let mut shared: Vec<&String> = old.keys().filter(|k| new.contains_key(*k)).collect();
            shared.sort();
            for key in shared {
                path.push(Value::String(key.clone()));
                diff_value(&old[key], &new[key], path, ops);
                path.pop();
            }
        }
        (Value::Array(old), Value::Array(new)) => {
            let mut before_list = old.clone();
            let (start, evicted) = evicted_run(old, new);
            for _ in 0..evicted {
                let mut child = path.clone();
                child.push(Value::from(start as i64));
                ops.push(json!({"op": "remove", "path": child}));
            }
            before_list.drain(start..start + evicted);
            let shared = before_list.len().min(new.len());
            for idx in start..shared {
                path.push(Value::from(idx as i64));
                diff_value(&before_list[idx], &new[idx], path, ops);
                path.pop();
            }
            if new.len() < before_list.len() {
                ops.push(json!({"op": "truncate", "path": path.clone(), "length": new.len()}));
            } else if new.len() > before_list.len() {
                ops.push(json!({
                    "op": "append",
                    "path": path.clone(),
                    "value": Value::Array(new[before_list.len()..].to_vec()),
                }));
            }
        }
        _ => {
            ops.push(json!({"op": "set", "path": path.clone(), "value": after}));
        }
    }
}

pub fn build_projection_patch(
    before: &Value,
    after: &Value,
    base_revision: i64,
    target_revision: i64,
) -> Value {
    let previous = match before {
        Value::Object(m) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    };
    let current = match after {
        Value::Object(m) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    };
    let mut operations = Vec::new();
    diff_value(&previous, &current, &mut Vec::new(), &mut operations);
    json!({
        "version": PROJECTION_PATCH_VERSION,
        "baseRevision": base_revision,
        "targetRevision": target_revision,
        "operations": operations,
    })
}

fn patch_err(msg: &str) -> CoreError {
    CoreError::new("ProjectionPatchError", msg)
}

fn update_at_path(
    value: &Value,
    path: &[Value],
    depth: usize,
    update: &dyn Fn(&Value) -> CoreResult<Value>,
) -> CoreResult<Value> {
    if depth >= path.len() {
        return update(value);
    }
    let part = &path[depth];
    if let Value::Array(items) = value {
        let idx = match strict_int(part) {
            Some(i) if i >= 0 && (i as usize) < items.len() => i as usize,
            _ => return Err(patch_err("Projection patch array path is out of bounds")),
        };
        let mut next = items.clone();
        next[idx] = update_at_path(&items[idx], path, depth + 1, update)?;
        return Ok(Value::Array(next));
    }
    let (Value::Object(map), Value::String(key)) = (value, part) else {
        return Err(patch_err("Projection patch object path is invalid"));
    };
    let mut next = map.clone();
    let child = update_at_path(
        map.get(key).unwrap_or(&Value::Null),
        path,
        depth + 1,
        update,
    )?;
    next.insert(key.clone(), child);
    Ok(Value::Object(next))
}

fn remove_at_path(value: &Value, path: &[Value]) -> CoreResult<Value> {
    let Some((leaf, parent)) = path.split_last() else {
        return Err(patch_err("Projection patch cannot remove its root"));
    };
    let leaf = leaf.clone();
    update_at_path(
        value,
        parent,
        0,
        &move |container: &Value| match container {
            Value::Array(items) => {
                let idx = match strict_int(&leaf) {
                    Some(i) if i >= 0 && (i as usize) < items.len() => i as usize,
                    _ => return Err(patch_err("Projection patch array removal is out of bounds")),
                };
                let mut next = items.clone();
                next.remove(idx);
                Ok(Value::Array(next))
            }
            Value::Object(map) => {
                let Value::String(key) = &leaf else {
                    return Err(patch_err("Projection patch object removal is invalid"));
                };
                let mut next = map.clone();
                next.shift_remove(key);
                Ok(Value::Object(next))
            }
            _ => Err(patch_err("Projection patch object removal is invalid")),
        },
    )
}

pub fn apply_projection_patch(projection: &Value, raw_patch: &Value) -> CoreResult<Value> {
    let Value::Object(patch) = raw_patch else {
        return Err(patch_err("Projection patch must be an object"));
    };
    let version = patch.get("version").and_then(strict_int);
    let Some(Value::Array(operations)) = patch.get("operations") else {
        return Err(patch_err("Projection patch version is unsupported"));
    };
    if version != Some(PROJECTION_PATCH_VERSION) {
        return Err(patch_err("Projection patch version is unsupported"));
    }
    let mut next = match projection {
        Value::Object(m) => Value::Object(m.clone()),
        _ => Value::Object(Map::new()),
    };
    for raw_op in operations {
        let Value::Object(op_map) = raw_op else {
            return Err(patch_err("Projection patch operation must be an object"));
        };
        let path = match op_map.get("path") {
            Some(Value::Array(p))
                if p.iter()
                    .all(|part| part.is_string() || strict_int(part).is_some_and(|i| i >= 0)) =>
            {
                p.clone()
            }
            _ => return Err(patch_err("Projection patch path is invalid")),
        };
        let value = op_map.get("value").cloned().unwrap_or(Value::Null);
        next = match op_map.get("op").and_then(Value::as_str) {
            Some("set") => update_at_path(&next, &path, 0, &|_| Ok(value.clone()))?,
            Some("remove") => remove_at_path(&next, &path)?,
            Some("append_text") => {
                let Value::String(suffix) = &value else {
                    return Err(patch_err("Projection text append value must be a string"));
                };
                update_at_path(&next, &path, 0, &|current| match current {
                    Value::String(text) => Ok(Value::String(format!("{text}{suffix}"))),
                    _ => Err(patch_err("Projection text append target must be a string")),
                })?
            }
            Some("append") => {
                let Value::Array(extra) = &value else {
                    return Err(patch_err("Projection list append value must be an array"));
                };
                update_at_path(&next, &path, 0, &|current| match current {
                    Value::Array(items) => {
                        let mut joined = items.clone();
                        joined.extend(extra.iter().cloned());
                        Ok(Value::Array(joined))
                    }
                    _ => Err(patch_err("Projection list append target must be an array")),
                })?
            }
            Some("truncate") => {
                let len = match op_map.get("length").and_then(strict_int) {
                    Some(n) if n >= 0 => n as usize,
                    _ => return Err(patch_err("Projection list truncation length is invalid")),
                };
                update_at_path(&next, &path, 0, &|current| match current {
                    Value::Array(items) if len <= items.len() => {
                        Ok(Value::Array(items[..len].to_vec()))
                    }
                    _ => Err(patch_err("Projection list truncation target is invalid")),
                })?
            }
            _ => return Err(patch_err("Projection patch operation is unsupported")),
        };
    }
    if !next.is_object() {
        return Err(patch_err("Projection patch result must be an object"));
    }
    Ok(next)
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
    "_anthropicContentBlocks",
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
    "_dispatch",
    "_subscription_quota",
    "trace_id",
];
const BROWSER_API_ROUND_DISPATCH_FIELDS: &[&str] = &["key", "key_tail", "model", "provider_id"];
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
const SNAPSHOT_CONTENT_MIN_BYTES: usize = 128;
const SNAPSHOT_REFERENCE_MIN_SAVINGS: usize = 64;
const SNAPSHOT_PROJECTION_MAX_REFERENCES: usize = 4096;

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
        let (attempt_id, task_id) = execution_identity(&Value::Object(segment.clone()));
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
    let seg_val = Value::Object(segment.clone());
    let rnd_val = Value::Object(round.clone());
    let (seg_att, seg_task) = execution_identity(&seg_val);
    let (rnd_att, rnd_task) = execution_identity(&rnd_val);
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
    let seg_lr = execution_llm_round(&seg_val);
    let rnd_lr = execution_llm_round(&rnd_val);
    if let (Some(a), Some(b)) = (seg_lr, rnd_lr) {
        if !py_eq(&a, &b) {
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

    if segments_opt.is_none() {
        let mut reserved_vec: Vec<String> = reserved_ids.into_iter().collect();
        reserved_vec.sort();
        return json!({
            "action": "assemble",
            "projection": Value::Object(projection),
            "preservedNotes": preserved.into_iter().map(Value::Object).collect::<Vec<_>>(),
            "reservedIds": reserved_vec,
        });
    }

    let mut segs = segments_opt.unwrap();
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

fn provider_replay_keys(field: &str) -> Option<&'static [&'static str]> {
    match field {
        "toolRounds" => Some(BROWSER_PRIVATE_TOOL_ROUND_FIELDS),
        "segments" => Some(BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS),
        _ => None,
    }
}

pub fn projection_without_provider_replay(projection: &Value) -> (Value, bool) {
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

fn patch_value_without_provider_replay(path: &[Value], op: &str, value: &Value) -> (Value, bool) {
    if path.is_empty() {
        return if op == "set" {
            projection_without_provider_replay(value)
        } else {
            (value.clone(), false)
        };
    }
    let Some(keys) = path[0].as_str().and_then(provider_replay_keys) else {
        return (value.clone(), false);
    };
    if path.len() == 1 && matches!(op, "set" | "append") {
        return items_without_keys(value, keys);
    }
    if path.len() == 2 && op == "set" && strict_int(&path[1]).is_some() {
        return item_without_keys(value, keys);
    }
    (value.clone(), false)
}

pub fn projection_patch_without_provider_replay(patch: &Value) -> (Value, bool) {
    let Some(map) = patch.as_object() else {
        return (patch.clone(), false);
    };
    let Some(Value::Array(operations)) = map.get("operations") else {
        return (patch.clone(), false);
    };
    let mut projected = Vec::with_capacity(operations.len());
    let mut changed = false;
    for op in operations {
        let Some(op_map) = op.as_object() else {
            projected.push(op.clone());
            continue;
        };
        let Some(Value::Array(path)) = op_map.get("path") else {
            projected.push(op.clone());
            continue;
        };
        let keys = path
            .first()
            .and_then(Value::as_str)
            .and_then(provider_replay_keys);
        if let Some(ks) = keys {
            if path.len() >= 3
                && strict_int(&path[1]).is_some()
                && path[2].as_str().is_some_and(|s| ks.contains(&s))
            {
                changed = true;
                continue;
            }
        }
        if let Some(val) = op_map.get("value") {
            let op_name = op_map.get("op").and_then(Value::as_str).unwrap_or("");
            let (stripped, val_changed) = patch_value_without_provider_replay(path, op_name, val);
            if val_changed {
                let mut copy = op_map.clone();
                copy.insert("value".into(), stripped);
                projected.push(Value::Object(copy));
                changed = true;
                continue;
            }
        }
        projected.push(op.clone());
    }
    if !changed {
        return (patch.clone(), false);
    }
    let mut out = map.clone();
    out.insert("operations".into(), Value::Array(projected));
    (Value::Object(out), true)
}

fn projection_payload_without_provider_replay(
    payload: &Map<String, Value>,
) -> (Map<String, Value>, bool) {
    let mut changed = false;
    let mut out = payload.clone();
    if let Some(p) = payload.get("projection") {
        let (v, c) = projection_without_provider_replay(p);
        if c {
            out.insert("projection".into(), v);
            changed = true;
        }
    }
    if let Some(pp) = payload.get("projectionPatch") {
        let (v, c) = projection_patch_without_provider_replay(pp);
        if c {
            out.insert("projectionPatch".into(), v);
            changed = true;
        }
    }
    if let Some(Value::Array(turns)) = payload.get("turns") {
        let mut any_t = false;
        let mut stripped = Vec::with_capacity(turns.len());
        for t in turns {
            let (v, c) = turn_without_provider_replay(t);
            any_t |= c;
            stripped.push(v);
        }
        if any_t {
            out.insert("turns".into(), Value::Array(stripped));
            changed = true;
        }
    }
    if let Some(Value::Array(tp)) = payload.get("turnPatches") {
        let mut any_tp = false;
        let mut stripped = Vec::with_capacity(tp.len());
        for ch in tp {
            if let Some(ch_map) = ch.as_object() {
                if let Some(src_patch) = ch_map.get("projectionPatch") {
                    let (v, c) = projection_patch_without_provider_replay(src_patch);
                    if c {
                        let mut copy = ch_map.clone();
                        copy.insert("projectionPatch".into(), v);
                        stripped.push(Value::Object(copy));
                        any_tp = true;
                        continue;
                    }
                }
            }
            stripped.push(ch.clone());
        }
        if any_tp {
            out.insert("turnPatches".into(), Value::Array(stripped));
            changed = true;
        }
    }
    (out, changed)
}

pub fn change_without_provider_replay(change: &Value) -> (Value, bool) {
    let Some(map) = change.as_object() else {
        return (change.clone(), false);
    };
    let Some(Value::Object(payload)) = map.get("payload") else {
        return (change.clone(), false);
    };
    if map.get("type").and_then(Value::as_str) == Some("attempt.event") {
        let Some(Value::Object(event)) = payload.get("event") else {
            return (change.clone(), false);
        };
        let Some(Value::Object(body)) = event.get("payload") else {
            return (change.clone(), false);
        };
        let (stripped, changed) = projection_payload_without_provider_replay(body);
        if !changed {
            return (change.clone(), false);
        }
        let mut new_event = event.clone();
        new_event.insert("payload".into(), Value::Object(stripped));
        let mut new_payload = payload.clone();
        new_payload.insert("event".into(), Value::Object(new_event));
        let mut out = map.clone();
        out.insert("payload".into(), Value::Object(new_payload));
        return (Value::Object(out), true);
    }
    let (stripped, changed) = projection_payload_without_provider_replay(payload);
    if !changed {
        return (change.clone(), false);
    }
    let mut out = map.clone();
    out.insert("payload".into(), Value::Object(stripped));
    (Value::Object(out), true)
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
        let trimmed_map = trimmed.as_object().unwrap();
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
            let expected_res = Value::Object(segment_result_from_round(round_map));
            if !tool_segment_matches_round(sm, round_map)
                || !py_eq(sm.get("result").unwrap_or(&Value::Null), &expected_res)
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

// --- Restoring browser evidence ---

fn paired_sources<'a>(
    client_ids: &[Option<String>],
    authority_ids: &[Option<String>],
    authority_items: &'a [Value],
) -> Vec<Option<&'a Value>> {
    if client_ids == authority_ids {
        return authority_items.iter().map(Some).collect();
    }
    let mut client_counts: HashMap<&str, usize> = HashMap::new();
    for id in client_ids.iter().flatten() {
        *client_counts.entry(id.as_str()).or_default() += 1;
    }
    let mut auth_counts: HashMap<&str, usize> = HashMap::new();
    for id in authority_ids.iter().flatten() {
        *auth_counts.entry(id.as_str()).or_default() += 1;
    }
    let mut auth_by_id: HashMap<&str, &'a Value> = HashMap::new();
    for (id_opt, item) in authority_ids.iter().zip(authority_items.iter()) {
        if let Some(id) = id_opt {
            if !id.is_empty() && auth_counts.get(id.as_str()).copied() == Some(1) {
                auth_by_id.insert(id.as_str(), item);
            }
        }
    }
    client_ids
        .iter()
        .map(|id_opt| match id_opt {
            Some(id) if !id.is_empty() && client_counts.get(id.as_str()).copied() == Some(1) => {
                auth_by_id.get(id.as_str()).copied()
            }
            _ => None,
        })
        .collect()
}

fn with_stored_replay_evidence(
    item: &Map<String, Value>,
    source: &Map<String, Value>,
    fields: &[&str],
    signed_field: &str,
) -> Option<Map<String, Value>> {
    let signed = py_eq(
        item.get(signed_field).unwrap_or(&Value::Null),
        source.get(signed_field).unwrap_or(&Value::Null),
    );
    let mut evidence = Map::new();
    let mut current = Map::new();
    for &f in fields {
        if signed {
            if let Some(v) = source.get(f) {
                evidence.insert(f.into(), v.clone());
            }
        }
        if let Some(v) = item.get(f) {
            current.insert(f.into(), v.clone());
        }
    }
    if py_eq(&Value::Object(current), &Value::Object(evidence.clone())) {
        return None;
    }
    let mut restored = Map::new();
    for (k, v) in item {
        if !fields.contains(&k.as_str()) {
            restored.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in evidence {
        restored.insert(k, v);
    }
    Some(restored)
}

fn round_identity_opt(item: &Value) -> Option<String> {
    let map = item.as_object()?;
    let raw = map
        .get("toolCallId")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    Some(py_strip(&raw).to_owned())
}

fn segment_identity_opt(item: &Value) -> Option<String> {
    let map = item.as_object()?;
    let t = map.get("type").unwrap_or(&Value::Null);
    let b = map.get("blockId").unwrap_or(&Value::Null);
    Some(py_json_dumps(&json!([t, b]), false, false, true))
}

pub fn projection_with_restored_browser_evidence(
    projection: &Value,
    authority: &Value,
) -> (Value, bool) {
    let (Some(proj), Some(auth)) = (projection.as_object(), authority.as_object()) else {
        return (projection.clone(), false);
    };
    let mut restored = proj.clone();
    let mut changed = false;

    if let (Some(Value::Array(c_rounds)), Some(Value::Array(a_rounds))) =
        (proj.get("toolRounds"), auth.get("toolRounds"))
    {
        let c_ids: Vec<Option<String>> = c_rounds.iter().map(round_identity_opt).collect();
        let a_ids: Vec<Option<String>> = a_rounds.iter().map(round_identity_opt).collect();
        let sources = paired_sources(&c_ids, &a_ids, a_rounds);
        let mut r_changed = false;
        let mut out_rounds = Vec::with_capacity(c_rounds.len());
        for (c_round, src_opt) in c_rounds.iter().zip(sources) {
            let (Some(cm), Some(sm)) = (c_round.as_object(), src_opt.and_then(Value::as_object))
            else {
                out_rounds.push(c_round.clone());
                continue;
            };
            if let Some(updated) =
                with_stored_replay_evidence(cm, sm, BROWSER_PRIVATE_TOOL_ROUND_FIELDS, "thinking")
            {
                out_rounds.push(Value::Object(updated));
                r_changed = true;
            } else {
                out_rounds.push(c_round.clone());
            }
        }
        if r_changed {
            restored.insert("toolRounds".into(), Value::Array(out_rounds));
            changed = true;
        }
    }

    if let (Some(Value::Array(c_segs)), Some(Value::Array(a_segs))) =
        (proj.get("segments"), auth.get("segments"))
    {
        let c_ids: Vec<Option<String>> = c_segs.iter().map(segment_identity_opt).collect();
        let a_ids: Vec<Option<String>> = a_segs.iter().map(segment_identity_opt).collect();
        let sources = paired_sources(&c_ids, &a_ids, a_segs);
        let mut s_changed = false;
        let mut out_segs = Vec::with_capacity(c_segs.len());
        for (c_seg, src_opt) in c_segs.iter().zip(sources) {
            let (Some(cm), Some(sm)) = (c_seg.as_object(), src_opt.and_then(Value::as_object))
            else {
                out_segs.push(c_seg.clone());
                continue;
            };
            if let Some(updated) =
                with_stored_replay_evidence(cm, sm, BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS, "text")
            {
                out_segs.push(Value::Object(updated));
                s_changed = true;
            } else {
                out_segs.push(c_seg.clone());
            }
        }
        if s_changed {
            restored.insert("segments".into(), Value::Array(out_segs));
            changed = true;
        }
    }

    if let (Some(p_ar), Some(a_ar)) = (proj.get("apiRounds"), auth.get("apiRounds")) {
        let (view, _) = api_rounds_for_browser(a_ar);
        if !py_eq(p_ar, a_ar) && py_eq(p_ar, &view) {
            restored.insert("apiRounds".into(), a_ar.clone());
            changed = true;
        }
    }
    if let (Some(p_tt), Some(a_tt)) = (proj.get("timingTrace"), auth.get("timingTrace")) {
        let (view, _) = timing_trace_for_browser(a_tt);
        if !py_eq(p_tt, a_tt) && py_eq(p_tt, &view) {
            restored.insert("timingTrace".into(), a_tt.clone());
            changed = true;
        }
    }

    if !changed {
        return (projection.clone(), false);
    }
    (Value::Object(restored), true)
}

// --- Snapshot projection references, shared tool documents, lazy legacy images ---

fn unique_text_segment_references(segments: &[Value]) -> HashMap<(String, String), String> {
    let mut block_id_counts: HashMap<String, usize> = HashMap::new();
    let mut candidates: HashMap<(String, String), Option<String>> = HashMap::new();
    for seg in segments {
        let Some(map) = seg.as_object() else {
            continue;
        };
        let bid = map.get("blockId").and_then(Value::as_str);
        if let Some(b) = bid {
            *block_id_counts.entry(b.to_owned()).or_default() += 1;
        }
        let stype = map.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(Value::String(txt)) = map.get("text") else {
            continue;
        };
        if !matches!(stype, "text" | "thinking") {
            continue;
        }
        let key = (stype.to_owned(), txt.clone());
        let cand = bid.filter(|s| !s.is_empty()).map(str::to_owned);
        match candidates.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.insert(None);
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(cand);
            }
        }
    }
    candidates
        .into_iter()
        .filter_map(|(k, v)| {
            let b = v?;
            if block_id_counts.get(&b).copied() == Some(1) {
                Some((k, b))
            } else {
                None
            }
        })
        .collect()
}

fn snapshot_reference_saves_bytes(inline: &Value, reference: &Value) -> bool {
    let inline_size = py_json_dumps(inline, false, false, true).len();
    let ref_size = py_json_dumps(reference, false, false, true).len();
    inline_size >= ref_size + SNAPSHOT_REFERENCE_MIN_SAVINGS
}

pub fn turns_with_referenced_projection_fields(
    stable_turns: &Value,
) -> (Value, Map<String, Value>) {
    let Some(turns) = stable_turns.as_array() else {
        return (stable_turns.clone(), Map::new());
    };
    let mut turn_id_counts: HashMap<&str, usize> = HashMap::new();
    for turn in turns {
        if let Some(tid) = turn
            .as_object()
            .and_then(|m| m.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            *turn_id_counts.entry(tid).or_default() += 1;
        }
    }
    let mut replacements: HashMap<usize, Value> = HashMap::new();
    let mut projection_refs = Map::new();
    let mut ref_count = 0usize;

    for (turn_idx, turn) in turns.iter().enumerate() {
        if ref_count >= SNAPSHOT_PROJECTION_MAX_REFERENCES {
            break;
        }
        let Some(tm) = turn.as_object() else {
            continue;
        };
        let status = tm
            .get("status")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if !BROWSER_TERMINAL_TURN_STATUSES.contains(&status.as_str()) {
            continue;
        }
        let Some(tid) = tm
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if turn_id_counts.get(tid).copied() != Some(1) {
            continue;
        }
        let Some(proj) = tm.get("projection").and_then(Value::as_object) else {
            continue;
        };
        let Some(segs) = proj.get("segments").and_then(Value::as_array) else {
            continue;
        };
        let seg_refs = unique_text_segment_references(segs);
        let mut turn_refs = Map::new();
        let mut proj_copy: Option<Map<String, Value>> = None;

        if let Some(Value::String(content)) = proj.get("content") {
            if let Some(cbid) = seg_refs.get(&("text".to_owned(), content.clone())) {
                let encoded_content_size =
                    py_json_dumps(&Value::String(content.clone()), false, false, true).len();
                let ref_obj_size =
                    py_json_dumps(&json!({tid: {"content": cbid}}), false, false, true).len();
                if encoded_content_size >= SNAPSHOT_CONTENT_MIN_BYTES
                    && encoded_content_size + "{\"content\":}".len()
                        >= ref_obj_size + SNAPSHOT_REFERENCE_MIN_SAVINGS
                {
                    let p = proj_copy.get_or_insert_with(|| proj.clone());
                    p.shift_remove("content");
                    turn_refs.insert("content".into(), Value::String(cbid.clone()));
                    ref_count += 1;
                }
            }
        }

        let mut projected_rounds: Option<Vec<Value>> = None;
        let mut round_thinking_refs = Map::new();
        if let Some(source_rounds) = proj.get("toolRounds").and_then(Value::as_array) {
            if ref_count < SNAPSHOT_PROJECTION_MAX_REFERENCES {
                let mut cid_counts: HashMap<&str, usize> = HashMap::new();
                for r in source_rounds {
                    if let Some(cid) = r
                        .as_object()
                        .and_then(|m| m.get("toolCallId"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        *cid_counts.entry(cid).or_default() += 1;
                    }
                }
                for (r_idx, r) in source_rounds.iter().enumerate() {
                    if ref_count >= SNAPSHOT_PROJECTION_MAX_REFERENCES {
                        break;
                    }
                    let Some(rm) = r.as_object() else {
                        continue;
                    };
                    let Some(cid) = rm
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if cid != py_strip(cid) || cid_counts.get(cid).copied() != Some(1) {
                        continue;
                    }
                    let Some(Value::String(thinking)) = rm.get("thinking") else {
                        continue;
                    };
                    let Some(tbid) = seg_refs.get(&("thinking".to_owned(), thinking.clone()))
                    else {
                        continue;
                    };
                    if !snapshot_reference_saves_bytes(
                        &json!({"thinking": thinking}),
                        &json!({cid: tbid}),
                    ) {
                        continue;
                    }
                    let pr = projected_rounds.get_or_insert_with(|| source_rounds.clone());
                    let mut r_copy = rm.clone();
                    r_copy.shift_remove("thinking");
                    pr[r_idx] = Value::Object(r_copy);
                    round_thinking_refs.insert(cid.into(), Value::String(tbid.clone()));
                    ref_count += 1;
                }
            }
        }

        if !round_thinking_refs.is_empty() {
            turn_refs.insert("roundThinking".into(), Value::Object(round_thinking_refs));
        }
        if turn_refs.is_empty() {
            continue;
        }
        let mut p = proj_copy.unwrap_or_else(|| proj.clone());
        if let Some(pr) = projected_rounds {
            p.insert("toolRounds".into(), Value::Array(pr));
        }
        let mut t_copy = tm.clone();
        t_copy.insert("projection".into(), Value::Object(p));
        replacements.insert(turn_idx, Value::Object(t_copy));
        projection_refs.insert(tid.into(), Value::Object(turn_refs));
    }

    if replacements.is_empty() {
        return (stable_turns.clone(), Map::new());
    }
    let mut out = turns.clone();
    for (idx, val) in replacements {
        out[idx] = val;
    }
    (Value::Array(out), projection_refs)
}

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

pub fn projection_helper_dispatch(name: &str, args: &Value) -> CoreResult<Value> {
    let empty = Map::new();
    let proj = args
        .get("projection")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    match name {
        "normalize_origin" => Ok(normalize_origin(proj).unwrap_or(Value::Null)),
        "normalize_translation" => Ok(normalize_translation(proj).unwrap_or(Value::Null)),
        "normalize_context" => Ok(normalize_context(proj).unwrap_or(Value::Null)),
        "normalize_compaction" => Ok(normalize_compaction(proj).unwrap_or(Value::Null)),
        "normalize_image_generation" => Ok(normalize_image_generation(proj).unwrap_or(Value::Null)),
        "normalize_rolled_back" => {
            Ok(normalize_rolled_back(args.get("value")).unwrap_or(Value::Null))
        }
        "evicted_run" => {
            let before = args
                .get("before")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let after = args
                .get("after")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let (start, count) = evicted_run(before, after);
            Ok(json!([start, count]))
        }
        other => Err(CoreError::value(format!(
            "unknown projection helper: {other}"
        ))),
    }
}

pub fn segments_helper_dispatch(name: &str, args: &Value) -> CoreResult<Value> {
    let seg_list = |key: &str| -> Vec<Map<String, Value>> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default()
    };
    let empty = Map::new();
    match name {
        "fallback_block_id" => {
            let seg = args
                .get("segment")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let pos = args.get("position").and_then(Value::as_u64).unwrap_or(0) as usize;
            Ok(Value::String(fallback_block_id(seg, pos)))
        }
        "missing_live_tool_round_positions" => {
            let segs = seg_list("segments");
            let mut covered: HashMap<String, usize> = HashMap::new();
            for seg in &segs {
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
            let mut missing: Vec<Value> = Vec::new();
            if let Some(Value::Array(rounds)) = args.get("tool_rounds") {
                for (pos, round) in rounds.iter().enumerate() {
                    let cid = round_segment_call_id(round);
                    if cid.is_empty() {
                        continue;
                    }
                    let occ = seen.get(&cid).copied().unwrap_or(0) + 1;
                    seen.insert(cid.clone(), occ);
                    if occ > covered.get(&cid).copied().unwrap_or(0) {
                        missing.push(Value::from(pos));
                    }
                }
            }
            Ok(Value::Array(missing))
        }
        "normalize_sidecar_blocks" => {
            let mut proj = args
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut reserved: Vec<String> =
                normalize_sidecar_blocks(&mut proj).into_iter().collect();
            reserved.sort();
            Ok(json!({
                "projection": Value::Object(proj),
                "reserved": reserved,
            }))
        }
        "live_content_already_narrated" => {
            let segs = seg_list("segments");
            let content = args.get("content").and_then(Value::as_str).unwrap_or("");
            let status = args.get("status").and_then(Value::as_str).unwrap_or("");
            Ok(Value::Bool(live_content_already_narrated(
                &segs, content, status,
            )))
        }
        "drop_narrated_live_terminal_mirror" => {
            let segs = seg_list("segments");
            let proj = args
                .get("projection")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let status = args.get("status").and_then(Value::as_str).unwrap_or("");
            let out = drop_narrated_live_terminal_mirror(segs, proj, status);
            Ok(Value::Array(out.into_iter().map(Value::Object).collect()))
        }
        "unique_rounds_by_call_id" => {
            let map = unique_rounds_by_call_id(args.get("tool_rounds"));
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k, Value::from(v));
            }
            Ok(Value::Object(out))
        }
        "tool_segment_id_counts" => {
            let segs = seg_list("segments");
            let counts = tool_segment_id_counts(&segs);
            let mut out = Map::new();
            for (k, v) in counts {
                out.insert(k, Value::from(v));
            }
            Ok(Value::Object(out))
        }
        "tool_segment_matches_round" => {
            let seg = args
                .get("segment")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let round = args
                .get("round_record")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Bool(tool_segment_matches_round(seg, round)))
        }
        "round_has_explicit_payload_compaction" => {
            let round = args
                .get("round_record")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Bool(round_has_explicit_payload_compaction(round)))
        }
        "segment_result_from_round" => {
            let round = args
                .get("round_record")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            Ok(Value::Object(segment_result_from_round(round)))
        }
        "reference_field_candidates" => {
            let Some(turns) = args.get("stable_turns").and_then(Value::as_array) else {
                return Ok(json!([]));
            };
            let mut tid_counts: HashMap<&str, usize> = HashMap::new();
            for turn in turns {
                if let Some(tid) = turn
                    .as_object()
                    .and_then(|m| m.get("turnId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    *tid_counts.entry(tid).or_default() += 1;
                }
            }
            let mut candidates: Vec<Value> = Vec::new();
            for (turn_idx, turn) in turns.iter().enumerate() {
                let Some(tm) = turn.as_object() else {
                    continue;
                };
                let status = tm
                    .get("status")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default();
                if !BROWSER_TERMINAL_TURN_STATUSES.contains(&status.as_str()) {
                    continue;
                }
                let Some(tid) = tm
                    .get("turnId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if tid_counts.get(tid).copied() != Some(1) {
                    continue;
                }
                let Some(proj) = tm.get("projection").and_then(Value::as_object) else {
                    continue;
                };
                let Some(segs) = proj.get("segments").and_then(Value::as_array) else {
                    continue;
                };
                let seg_refs = unique_text_segment_references(segs);
                let content_bid = proj
                    .get("content")
                    .and_then(Value::as_str)
                    .and_then(|c| seg_refs.get(&("text".to_owned(), c.to_owned())).cloned());
                let mut rt_cands: Vec<Value> = Vec::new();
                if let Some(source_rounds) = proj.get("toolRounds").and_then(Value::as_array) {
                    let mut cid_counts: HashMap<&str, usize> = HashMap::new();
                    for r in source_rounds {
                        if let Some(cid) = r
                            .as_object()
                            .and_then(|m| m.get("toolCallId"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            *cid_counts.entry(cid).or_default() += 1;
                        }
                    }
                    for (r_idx, r) in source_rounds.iter().enumerate() {
                        let Some(rm) = r.as_object() else {
                            continue;
                        };
                        let Some(cid) = rm
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        if cid != py_strip(cid) || cid_counts.get(cid).copied() != Some(1) {
                            continue;
                        }
                        if let Some(thinking) = rm.get("thinking").and_then(Value::as_str) {
                            if let Some(tbid) =
                                seg_refs.get(&("thinking".to_owned(), thinking.to_owned()))
                            {
                                rt_cands.push(json!({
                                    "roundIdx": r_idx,
                                    "toolCallId": cid,
                                    "blockId": tbid,
                                }));
                            }
                        }
                    }
                }
                if content_bid.is_some() || !rt_cands.is_empty() {
                    candidates.push(json!({
                        "turnIdx": turn_idx,
                        "turnId": tid,
                        "contentBlockId": content_bid,
                        "roundThinking": rt_cands,
                    }));
                }
            }
            Ok(Value::Array(candidates))
        }
        other => Err(CoreError::value(format!(
            "unknown segments helper: {other}"
        ))),
    }
}
