//! Project a stored Turn snapshot into the generated browser's reference view.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use tofu_conversation_sync::tool_results::turns_with_lazy_tool_results;
use tofu_core_lib::pycompat::{py_str, py_truthy};
use tofu_core_lib::turn_projection::{
    projection_with_reference_tool_segments, stable_segments_finalize, stable_segments_prepare,
    turn_without_provider_replay, turns_with_lazy_legacy_images, turns_with_shared_tool_documents,
};
use tofu_tasks_handlers::segments::{merge_injected_note_segments, SEG_SYSTEM_NOTE};
use tofu_tasks_handlers::wave4_pipeline::assemble_archived_rounds_and_tail;

// TurnSystemNoteSegment.reason in contracts/conversation_sync_v3.yaml.
const TURN_SYSTEM_NOTE_REASON_MAX_CHARS: usize = 160;

pub(super) fn normalize_legacy(turn: &mut Value) -> bool {
    let actor = turn["actor"].as_str().unwrap_or("assistant");
    let status = turn["status"].as_str().unwrap_or("completed");
    let prepared = stable_segments_prepare(&turn["projection"], actor, status, false);
    turn["projection"] = match prepared["action"].as_str() {
        Some("done") => prepared["projection"].clone(),
        Some("assemble") if !matches!(status, "pending" | "running") => {
            assemble_legacy_projection(&prepared, actor, status)
        }
        _ => return false,
    };
    true
}

fn assemble_legacy_projection(prepared: &Value, actor: &str, status: &str) -> Value {
    let projection = &prepared["projection"];
    let rounds = projection["toolRounds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text = |field| {
        projection
            .get(field)
            .filter(|value| py_truthy(value))
            .map(py_str)
            .unwrap_or_default()
    };
    let segments = assemble_archived_rounds_and_tail(rounds, &text("content"), &text("thinking"));
    let segments = restore_saved_notes(
        segments,
        prepared["preservedNotes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    let reserved_ids = prepared["reservedIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    stable_segments_finalize(
        projection,
        &Value::Array(segments),
        actor,
        status,
        &reserved_ids,
        true,
    )
}

fn restore_saved_notes(segments: Vec<Value>, saved: &[Value]) -> Vec<Value> {
    if saved.is_empty() {
        return segments;
    }
    let by_block_id: HashMap<_, _> = saved
        .iter()
        .filter_map(|note| {
            let id = note["blockId"].as_str().filter(|id| !id.is_empty())?;
            Some((id, note))
        })
        .collect();
    let notes: Vec<_> = saved
        .iter()
        .map(|note| {
            let mut entry = note.clone();
            entry["kind"] = note["noteKind"].clone();
            entry
        })
        .collect();
    // Preparation has already normalized note kinds and actions.
    let vocabulary = |field| {
        notes
            .iter()
            .filter_map(|note| note[field].as_str())
            .map(str::to_owned)
            .collect::<HashSet<_>>()
    };
    let mut merged = merge_injected_note_segments(
        segments,
        &notes,
        &vocabulary("kind"),
        &vocabulary("action"),
        TURN_SYSTEM_NOTE_REASON_MAX_CHARS,
    );
    for segment in &mut merged {
        if segment["type"] == SEG_SYSTEM_NOTE {
            if let Some(saved) = segment["blockId"]
                .as_str()
                .and_then(|id| by_block_id.get(id))
            {
                *segment = (**saved).clone();
            }
        }
    }
    merged
}

pub(super) fn apply(
    envelope: &mut Map<String, Value>,
    conversation_id: &str,
    owner_scope: &str,
    lazy_tool_results: bool,
    strip_provider_replay: bool,
) {
    let Some(Value::Array(mut turns)) = envelope.remove("turns") else {
        return;
    };
    for turn in &mut turns {
        let status = turn["status"].as_str().unwrap_or_default();
        let (projection, changed) =
            projection_with_reference_tool_segments(&turn["projection"], status);
        if changed {
            turn["projection"] = projection;
        }
        // Pending and running projections remain the patch base. The matching
        // browser SSE stream omits these same provider-only fields.
        if strip_provider_replay {
            let (public, changed) = turn_without_provider_replay(turn);
            if changed {
                *turn = public;
            }
        }
    }
    let mut turns =
        turns_with_lazy_legacy_images(&Value::Array(turns), &json!(conversation_id), owner_scope);
    if lazy_tool_results {
        turns = turns_with_lazy_tool_results(&turns, conversation_id, owner_scope);
    }
    let (turns, shared_documents) = turns_with_shared_tool_documents(&turns);
    envelope.insert("turns".into(), turns);
    if !shared_documents.is_empty() {
        envelope.insert(
            "sharedToolDocuments".into(),
            Value::Object(shared_documents),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_defers_only_settled_output_and_strips_replay_from_live_patch_bases() {
        let output = "document contents\n".repeat(400);
        let turn = |id, state| {
            json!({"turnId":id,"status":state,"projectionRevision":8,"projection":{
                "segments":[
                    {"type":"tool_use","id":"read-once","blockId":"tool:read-once","roundRef":"read-once"},
                    {"type":"thinking","blockId":"think","text":"Reasoning","signature":"provider-only"},
                ],
                "toolRounds":[{
                    "toolName":"read_files","toolCallId":"read-once","status":"done",
                    "toolContent":output,"result":{"content":output,"ok":true},
                    "thinkingSignature":"provider-signature","_responsesItems":[{"private":true}],
                }]
            }})
        };
        let mut env = json!({"turns":[turn("settled","completed"),turn("live","running")]})
            .as_object()
            .unwrap()
            .clone();
        apply(
            &mut env,
            "conversation",
            "authenticated-detail-scope",
            true,
            true,
        );
        let settled = &env["turns"][0]["projection"]["toolRounds"][0];
        assert!(settled.get("toolContent").is_none());
        assert_eq!(settled["_snapshotToolResult"]["turnId"], "settled");
        assert_eq!(settled["_snapshotToolResult"]["projectionRevision"], 8);
        assert_eq!(
            settled["_snapshotToolResult"]["ownerScope"],
            "authenticated-detail-scope"
        );
        let live_projection = &env["turns"][1]["projection"];
        let live = &live_projection["toolRounds"][0];
        assert_eq!(live["toolContent"], output);
        assert!(live.get("_snapshotToolResult").is_none());
        assert!(live.get("thinkingSignature").is_none());
        assert!(live.get("_responsesItems").is_none());
        assert!(live_projection["segments"][1].get("signature").is_none());
        assert_eq!(live_projection["segments"][1]["text"], "Reasoning");
    }
}
