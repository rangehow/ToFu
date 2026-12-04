//! Project a stored Turn snapshot into the generated browser's reference view.

use serde_json::{json, Map, Value};
use tofu_conversation_sync::tool_results::turns_with_lazy_tool_results;
use tofu_core_lib::turn_projection::{
    projection_with_reference_tool_segments, stable_segments_prepare, turn_without_provider_replay,
    turns_with_lazy_legacy_images, turns_with_shared_tool_documents,
};

pub(super) fn normalize_legacy(turn: &mut Value) -> bool {
    let normalized = stable_segments_prepare(
        &turn["projection"],
        turn["actor"].as_str().unwrap_or("assistant"),
        turn["status"].as_str().unwrap_or("completed"),
        false,
    );
    if normalized["action"] != "done" {
        return false;
    }
    turn["projection"] = normalized["projection"].clone();
    true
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
