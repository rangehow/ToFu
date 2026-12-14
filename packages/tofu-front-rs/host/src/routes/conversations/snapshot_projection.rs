//! Project a stored Turn snapshot into the generated browser's reference view.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use tofu_conversation_sync::tool_results::turns_with_lazy_tool_results_in_place;
use tofu_core_utils::pycompat::{py_str, py_truthy};
use tofu_core_utils::turn_projection::{
    projection_with_reference_tool_segments_in_place, stable_segments_finalize,
    stable_segments_prepare, turn_without_provider_replay_in_place,
    turns_with_lazy_legacy_images_in_place, turns_with_shared_tool_documents_in_place,
};
use tofu_tasks::segments::{
    assemble_archived_rounds_and_tail, merge_injected_note_segments, SEG_SYSTEM_NOTE,
};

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
        let terminal_status = match turn.get("status").and_then(Value::as_str) {
            Some("completed") => Some("completed"),
            Some("failed") => Some("failed"),
            Some("interrupted") => Some("interrupted"),
            Some("truncated") => Some("truncated"),
            _ => None,
        };
        if let Some(status) = terminal_status {
            if let Some(proj) = turn.as_object_mut().and_then(|t| t.get_mut("projection")) {
                projection_with_reference_tool_segments_in_place(proj, status);
            }
        }
        // Pending and running projections remain the patch base. The matching
        // browser SSE stream omits these same provider-only fields.
        if strip_provider_replay {
            turn_without_provider_replay_in_place(turn);
        }
    }
    turns_with_lazy_legacy_images_in_place(&mut turns, conversation_id, owner_scope);
    if lazy_tool_results {
        turns_with_lazy_tool_results_in_place(&mut turns, conversation_id, owner_scope);
    }
    let shared_documents = turns_with_shared_tool_documents_in_place(&mut turns);
    envelope.insert("turns".into(), Value::Array(turns));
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
    use serde_json::json;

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

    #[ignore]
    #[test]
    fn bench_p2_snapshot_projection_and_normalize_100_turns() {
        use std::hint::black_box;
        use std::time::Instant;

        let shared_doc =
            "fn shared_module_source() {\n    // Repeated file read across turns\n}\n".repeat(120);
        let turns_template: Vec<Value> = (0..100usize)
            .map(|t| {
                let unique_out = format!("turn-{t:03}: {}", "line of build/search output data 0123456789abcdef\n".repeat(260));
                let read_out = if t % 5 == 0 {
                    shared_doc.clone()
                } else {
                    unique_out.clone()
                };
                let call1 = format!("call-{t}-1");
                let call2 = format!("call-{t}-2");
                json!({
                    "turnId": format!("turn-{t:04}"),
                    "conversationId": "conv-bench",
                    "actor": "assistant",
                    "status": "completed",
                    "projectionRevision": 4,
                    "projection": {
                        "content": format!("Completed analysis for turn {t} with detailed explanation.\n{}", "summary sentence ".repeat(30)),
                        "thinking": "Reasoning step ".repeat(40),
                        "segments": [
                            {"type": "thinking", "blockId": format!("think-{t}"), "text": "Reasoning step ".repeat(40), "signature": "sig-provider-blob", "terminal": true},
                            {
                                "type": "tool_use",
                                "id": call1,
                                "blockId": format!("tool:{call1}"),
                                "name": "read_files",
                                "input": {"path": format!("src/mod_{t}.rs")},
                                "result": {"content": read_out, "ok": true}
                            },
                            {
                                "type": "tool_use",
                                "id": call2,
                                "blockId": format!("tool:{call2}"),
                                "name": "run_command",
                                "input": {"command": "cargo test"},
                                "result": {"content": unique_out, "ok": true}
                            },
                            {"type": "text", "blockId": "text:terminal", "text": "old", "terminal": true, "deliverable": true}
                        ],
                        "toolRounds": [
                            {
                                "toolName": "read_files",
                                "toolCallId": call1,
                                "status": "done",
                                "toolArgs": {"path": format!("src/mod_{t}.rs")},
                                "toolContent": read_out,
                                "result": {"content": read_out, "ok": true},
                                "thinkingSignature": "sig-blob",
                                "_responsesItems": [{"type": "reasoning", "encrypted": "abc"}]
                            },
                            {
                                "toolName": "run_command",
                                "toolCallId": call2,
                                "status": "done",
                                "toolArgs": {"command": "cargo test"},
                                "toolContent": unique_out,
                                "results": [{"exitCode": 0, "output": unique_out}],
                                "result": {"content": unique_out, "ok": true}
                            }
                        ],
                        "apiRounds": [
                            {
                                "model": "claude-sonnet-4-5",
                                "usage": {"input_tokens": 50_000, "output_tokens": 1_200, "extra_private": 1},
                                "cost": {"costUsd": 0.12, "costCny": 0.87, "extra": true}
                            }
                        ],
                        "timingTrace": {"totalMs": 1200, "spans": [{"kind": "llm", "ms": 800}]}
                    }
                })
            })
            .collect();

        let payload_bytes = serde_json::to_vec(&turns_template).unwrap().len();
        let iterations = 10usize;
        let mut samples_ms = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let mut turns = turns_template.clone();
            let t0 = Instant::now();
            for turn in &mut turns {
                super::super::adapt_turn_read(turn);
                assert!(super::super::normalize_public_turn(turn));
            }
            let mut env = Map::new();
            env.insert("turns".to_owned(), Value::Array(turns));
            apply(&mut env, "conv-bench", "owner-scope-1", true, true);
            let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
            black_box(&env);
            samples_ms.push(elapsed);
        }
        samples_ms.sort_by(|a, b| a.total_cmp(b));
        let median = samples_ms[iterations / 2];
        let mean = samples_ms.iter().sum::<f64>() / iterations as f64;
        println!(
            "BENCH_P2_SNAPSHOT_PROJECTION turns=100 payload_mb={:.2} median_ms={:.3} mean_ms={:.3}",
            payload_bytes as f64 / (1024.0 * 1024.0),
            median,
            mean
        );
    }
}
