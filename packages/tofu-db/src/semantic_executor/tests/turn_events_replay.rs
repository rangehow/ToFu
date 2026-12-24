//! Domain semantic-executor tests: turn events replay.

use super::*;

#[test]
fn turn_event_record_atomically_advances_projection_attempt_sync_and_carried_event() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "event-record-conversation",
                "user_id": 11,
                "title": "Event record",
                "settings": {}
            }),
            Some("event-record-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    let seeded = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "event-record-conversation",
                "user_id": 11,
                "command_id": "event-record-seed",
                "actor": "assistant",
                "kind": "reply",
                "status": "completed",
                "projection": {"content": "", "thinking": "", "segments": []},
                "settlement": {"outcome": "completed", "cause": "seed", "resumeOptions": []},
                "turn_id": "event-record-turn",
                "created_at": 1_100
            }),
            Some("event-record-seed-command"),
        ),
        1_100,
    )
    .unwrap();
    assert_eq!(seeded["turn"]["projectionRevision"], 1);
    let created_attempt = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "event-record-conversation",
                "turn_id": "event-record-turn",
                "user_id": 11,
                "command_id": "event-record-attempt",
                "operation": "regenerate",
                "target_actor": "assistant",
                "target_kind": "reply",
                "expected_projection_revision": 1,
                "config": {}
            }),
            Some("event-record-attempt-command"),
        ),
        1_150,
    )
    .unwrap();
    let attempt_id = created_attempt["attempt"]["attemptId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id": attempt_id, "task_id": "event-task", "user_id": 11}),
            Some("event-record-bind"),
        ),
        1_200,
    )
    .unwrap();
    let live = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "task_id": "event-task",
                "slim": true,
                "content": "hello",
                "thinking": "working",
                "event_payload": {"phase": "generating", "projection": {"duplicate": true}},
                "task_event": {
                    "task_id": "event-task",
                    "sequence": 1,
                    "event": {"type": "delta", "content": "hello"}
                },
                "now": 1_300
            }),
            Some("event-record-live"),
        ),
        1_300,
    )
    .unwrap();
    assert_eq!(live["applied"], true);
    assert_eq!(live["status"], "running");
    assert!(live["task_event"].is_object());
    let live_revision = live["projection_revision"].as_u64().unwrap();
    let replay = execute(
        &mut database,
        &request(
            "turn.events.list",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "projection_mode": "patch"
            }),
            None,
        ),
        1_301,
    )
    .unwrap();
    let live_event = replay.as_array().unwrap().last().unwrap();
    assert_eq!(
        live_event["payload"]["projectionPatch"]["baseRevision"],
        live_revision - 1
    );
    assert!(live_event["payload"].get("projection").is_none());

    execute(
        &mut database,
        &request(
            "turn.perception.record",
            11,
            json!({
                "conversation_id": "event-record-conversation",
                "turn_id": "event-record-turn",
                "attempt_id": attempt_id,
                "user_id": 11,
                "observation": {
                    "observationId": "event:paint:1",
                    "attemptId": attempt_id,
                    "kind": "phase_painted",
                    "clientId": "page",
                    "receivedAt": 1_310,
                    "paintedAt": 1_320
                }
            }),
            Some("event-record-perception"),
        ),
        1_320,
    )
    .unwrap();
    let terminal = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "task_id": "event-task",
                "terminal": true,
                "status": "completed",
                "projection": {
                    "content": "hello world",
                    "thinking": "done",
                    "segments": [],
                    "timingTrace": {"status": "completed", "spans": []}
                },
                "settlement": {"outcome": "completed", "cause": "finished", "resumeOptions": []},
                "event_payload": {"phase": null},
                "now": 1_400
            }),
            Some("event-record-terminal"),
        ),
        1_400,
    )
    .unwrap();
    assert_eq!(terminal["applied"], true);
    assert_eq!(terminal["projection_revision"], live_revision + 1);
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "event-record-conversation",
                "turn_id": "event-record-turn",
                "user_id": 11
            }),
            None,
        ),
        1_500,
    )
    .unwrap();
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["projection"]["content"], "hello world");
    assert_eq!(
        turn["projection"]["timingTrace"]["clientObservations"][0]["observationId"],
        "event:paint:1"
    );
    let attempt = execute(
        &mut database,
        &request(
            "turn.attempt.get",
            11,
            json!({"attempt_id": attempt_id, "user_id": 11}),
            None,
        ),
        1_501,
    )
    .unwrap();
    assert_eq!(attempt["status"], "completed");
    let events = execute(
        &mut database,
        &request(
            "event.list",
            11,
            json!({"task_id": "event-task", "user_id": 11}),
            None,
        ),
        1_502,
    )
    .unwrap();
    assert_eq!(events.as_array().unwrap().len(), 1);
}

/// Regression for the 2026-09-16 cutover wedge: producers diff against
/// the stable-segment read, so a positional `segments[0]` patch must
/// apply even when the stored pair projection still has `segments: []`,
/// and the committed replay patch must remain applicable to the exact
/// previous wire document (normalization delta included).
#[test]
fn turn_event_record_applies_structural_patch_over_unseeded_storage() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "segments-conversation",
                "user_id": 11,
                "title": "Segments",
                "settings": {}
            }),
            Some("segments-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "segments-conversation",
                "user_id": 11,
                "command_id": "segments-pair",
                "input_projection": {"content": "question"},
                "config": {},
                "now": 1_100
            }),
            Some("segments-pair-command"),
        ),
        1_100,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap();
    assert_eq!(pair["turn"]["projectionRevision"], 1);
    assert_eq!(
        pair["turn"]["projection"]["segments"],
        json!([]),
        "the wire base starts without the producer seed"
    );
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id": attempt_id, "task_id": "segments-task", "user_id": 11}),
            Some("segments-bind"),
        ),
        1_200,
    )
    .unwrap();
    // The exact producer patch family from the wedged production turn:
    // positional operations against the stable-segment baseline.
    let structural = execute(
            &mut database,
            &request(
                "turn.event.record",
                11,
                json!({
                    "attempt_id": attempt_id,
                    "user_id": 11,
                    "task_id": "segments-task",
                    "event_type": "projection_updated",
                    "event_payload": {"phase": null, "updateKind": "delta"},
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": 2,
                        "targetRevision": 3,
                        "operations": [
                            {"op": "set", "path": ["segments", 0, "blockId"], "value": "thinking:terminal"},
                            {"op": "set", "path": ["segments", 0, "deliverable"], "value": false},
                            {"op": "append_text", "path": ["segments", 0, "text"], "value": "The"},
                            {"op": "set", "path": ["segments", 0, "type"], "value": "thinking"},
                            {"op": "append", "path": ["segments"], "value": [{
                                "type": "text",
                                "blockId": "text:terminal",
                                "text": "",
                                "deliverable": true,
                                "terminal": true
                            }]},
                            {"op": "append_text", "path": ["thinking"], "value": "The"}
                        ]
                    },
                    "projection_segments_stable": true,
                    "task_event": {
                        "task_id": "segments-task",
                        "sequence": 1,
                        "event": {"type": "delta", "thinking": "The"}
                    },
                    "now": 1_300
                }),
                Some("segments-structural"),
            ),
            1_300,
        )
        .unwrap();
    assert_eq!(structural["applied"], true);
    // turn.attempt.bind already advanced the pair revision 1 -> 2.
    assert_eq!(structural["projection_revision"], 3);
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "segments-conversation",
                "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        1_400,
    )
    .unwrap();
    assert_eq!(turn["projection"]["thinking"], "The");
    assert_eq!(
        turn["projection"]["segments"],
        json!([
            {
                "type": "thinking",
                "blockId": "thinking:terminal",
                "text": "The",
                "deliverable": false,
                "terminal": true
            },
            {
                "type": "text",
                "blockId": "text:terminal",
                "text": "",
                "deliverable": true,
                "terminal": true
            }
        ]),
        "the stored next projection is the seeded producer baseline"
    );
    // The committed replay patch applies to the exact previous wire
    // document (segments: []), carrying the normalization delta.
    let replay = execute(
        &mut database,
        &request(
            "turn.events.list",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "projection_mode": "patch"
            }),
            None,
        ),
        1_401,
    )
    .unwrap();
    let structural_event = replay.as_array().unwrap().last().unwrap().clone();
    let replay_patch = structural_event["payload"]["projectionPatch"]
        .as_object()
        .unwrap()
        .clone();
    let wire_base = json!({"content": "", "thinking": "", "segments": [], "toolRounds": []})
        .as_object()
        .unwrap()
        .clone();
    let rebuilt =
        crate::turn_projection_patch::apply_projection_patch(Some(&wire_base), &replay_patch)
            .unwrap();
    assert_eq!(
        Value::Object(rebuilt),
        turn["projection"].clone(),
        "raw replay bases converge on the seeded next projection"
    );
}

/// The resident engine's full projections carry only
/// content/thinking/toolRounds (no `segments`, no stable attestation).
/// Publishing that set-root patch verbatim replaces the client's
/// projection with a segment-less document, so live clients never render
/// thinking/tool blocks mid-turn. The committed replay patch must carry
/// the storage-normalized segments instead.
#[test]
fn turn_event_record_normalizes_unstable_full_projection_replay_patch() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "unstable-conversation",
                "user_id": 11,
                "title": "Unstable",
                "settings": {}
            }),
            Some("unstable-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "unstable-conversation",
                "user_id": 11,
                "command_id": "unstable-pair",
                "input_projection": {"content": "question"},
                "config": {},
                "now": 1_100
            }),
            Some("unstable-pair-command"),
        ),
        1_100,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id": attempt_id, "task_id": "unstable-task", "user_id": 11}),
            Some("unstable-bind"),
        ),
        1_200,
    )
    .unwrap();
    // turn.attempt.bind already advanced the pair revision 1 -> 2.
    let applied = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "task_id": "unstable-task",
                "status": "running",
                "event_type": "projection_updated",
                "event_payload": {"updateKind": "tool_complete"},
                "projection_patch": {
                    "version": 1,
                    "baseRevision": 2,
                    "targetRevision": 3,
                    "operations": [
                        {"op": "set", "path": [], "value": {
                            "content": "",
                            "thinking": "reasoning text",
                            "toolRounds": [{
                                "toolCallId": "call-1",
                                "toolName": "run_command",
                                "toolContent": "output",
                                "status": "done"
                            }],
                            "usage": {}
                        }}
                    ]
                },
                "task_event": {
                    "task_id": "unstable-task",
                    "sequence": 1,
                    "event": {"type": "tool_complete"}
                },
                "now": 1_300
            }),
            Some("unstable-full-projection"),
        ),
        1_300,
    )
    .unwrap();
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["projection_revision"], 3);
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "unstable-conversation",
                "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        1_400,
    )
    .unwrap();
    let segments = turn["projection"]["segments"].as_array().unwrap();
    assert!(
        segments.iter().any(|segment| {
            segment["type"] == "thinking" && segment["text"] == "reasoning text"
        }),
        "stored projection carries the thinking segment: {segments:?}"
    );
    assert!(
        segments
            .iter()
            .any(|segment| { segment["type"] == "tool_use" && segment["id"] == "call-1" }),
        "stored projection carries the tool segment: {segments:?}"
    );
    let replay = execute(
        &mut database,
        &request(
            "turn.events.list",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "projection_mode": "patch"
            }),
            None,
        ),
        1_401,
    )
    .unwrap();
    let live_event = replay.as_array().unwrap().last().unwrap().clone();
    let replay_patch = live_event["payload"]["projectionPatch"]
        .as_object()
        .unwrap()
        .clone();
    let wire_base = json!({"content": "", "thinking": "", "segments": [], "toolRounds": []})
        .as_object()
        .unwrap()
        .clone();
    let rebuilt =
        crate::turn_projection_patch::apply_projection_patch(Some(&wire_base), &replay_patch)
            .unwrap();
    assert_eq!(
        Value::Object(rebuilt),
        turn["projection"].clone(),
        "the published replay patch carries the normalized segments"
    );
}

/// Historical producers wrote `initiator` at the projection top level,
/// which the sync wire contract does not declare there. Reads must fold
/// it into `origin` instead of leaking it into the snapshot.
#[test]
fn turn_read_folds_top_level_initiator_into_origin() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "initiator-conversation",
                "user_id": 11,
                "title": "Initiator",
                "settings": {}
            }),
            Some("initiator-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "initiator-conversation",
                "user_id": 11,
                "command_id": "initiator-pair",
                "input_projection": {
                    "content": "background finished",
                    "initiator": "proactive",
                    "_initiator": "proactive",
                    "_proactive": true
                },
                "config": {},
                "now": 1_100
            }),
            Some("initiator-pair-command"),
        ),
        1_100,
    )
    .unwrap();
    let input_turn_id = pair["submittedTurn"]["turnId"].as_str().unwrap();
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "initiator-conversation",
                "turn_id": input_turn_id,
                "user_id": 11
            }),
            None,
        ),
        1_200,
    )
    .unwrap();
    assert!(
        turn["projection"].get("initiator").is_none(),
        "top-level initiator must not leak into the wire projection: {}",
        turn["projection"]
    );
    assert_eq!(turn["projection"]["origin"]["initiator"], "proactive");
}

/// `turn.create_pair` must fold any legacy top-level `projection.initiator`
/// into `projection.origin` on write, so neither the immediate response nor
/// the live `turn.upsert` sync event ever emits an undeclared top-level
/// `initiator` field.
#[test]
fn turn_create_pair_folds_top_level_initiator_into_origin_in_write_and_sync_event() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "initiator-write-conv",
                "user_id": 11,
                "title": "Initiator Write",
                "settings": {}
            }),
            Some("initiator-write-create"),
        ),
        1_000,
    )
    .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "initiator-write-conv",
                "user_id": 11,
                "command_id": "initiator-write-pair",
                "input_actor": "virtual_user",
                "input_projection": {
                    "content": "operator repair notice",
                    "initiator": "operator"
                },
                "config": {},
                "now": 1_100
            }),
            Some("initiator-write-pair-cmd"),
        ),
        1_100,
    )
    .unwrap();
    let submitted_proj = &pair["submittedTurn"]["projection"];
    assert!(
        submitted_proj.get("initiator").is_none(),
        "create_pair response must not leak top-level initiator: {submitted_proj}"
    );
    assert_eq!(
        submitted_proj["origin"],
        json!({"blockId": "origin", "initiator": "operator"})
    );
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "initiator-write-conv",
                "user_id": 11,
                "after": 0,
                "limit": 50
            }),
            None,
        ),
        1_150,
    )
    .unwrap();
    let upsert = changes["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["type"] == "turn.upsert")
        .expect("turn.upsert sync event");
    let upsert_proj = &upsert["payload"]["turns"][0]["projection"];
    assert!(
        upsert_proj.get("initiator").is_none(),
        "live turn.upsert sync event must not leak top-level initiator: {upsert_proj}"
    );
    assert_eq!(
        upsert_proj["origin"],
        json!({"blockId": "origin", "initiator": "operator"})
    );
}

/// Multi-round unattested full-document projections (no `segments` field)
/// must keep Round 1's pre-tool thinking, narration, and completed tool
/// BEFORE Round 2's terminal thinking and final answer, both mid-turn and
/// at terminal settlement.
#[test]
fn turn_event_record_multi_round_full_projection_preserves_chronological_segment_order() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "multi-round-conv",
                "user_id": 11,
                "title": "Multi Round",
                "settings": {}
            }),
            Some("multi-round-create"),
        ),
        1_000,
    )
    .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "multi-round-conv",
                "user_id": 11,
                "command_id": "multi-round-pair",
                "input_projection": {"content": "inspect file"},
                "config": {},
                "now": 1_100
            }),
            Some("multi-round-pair-cmd"),
        ),
        1_100,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id": attempt_id, "task_id": "multi-round-task", "user_id": 11}),
            Some("multi-round-bind"),
        ),
        1_200,
    )
    .unwrap();
    let round2_payload = json!({
        "content": "Final answer.",
        "thinking": "T2",
        "toolRounds": [{
            "toolCallId": "call-1",
            "toolName": "read_file",
            "toolArgs": "{\"path\":\"lib.rs\"}",
            "toolContent": "fn main() {}",
            "status": "done",
            "llmRound": 1,
            "thinking": "T1",
            "assistantContent": "Checking lib.rs."
        }],
        "usage": {}
    });
    execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "task_id": "multi-round-task",
                "status": "running",
                "event_type": "projection_updated",
                "event_payload": {"updateKind": "round_end"},
                "projection_patch": {
                    "version": 1,
                    "baseRevision": 2,
                    "targetRevision": 3,
                    "operations": [
                        {"op": "set", "path": [], "value": round2_payload}
                    ]
                },
                "task_event": {
                    "task_id": "multi-round-task",
                    "sequence": 1,
                    "event": {"type": "round_end"}
                },
                "now": 1_300
            }),
            Some("multi-round-running"),
        ),
        1_300,
    )
    .unwrap();
    let running_turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "multi-round-conv",
                "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        1_350,
    )
    .unwrap();
    let running_blocks: Vec<(&str, &str)> = running_turn["projection"]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|seg| {
            (
                seg["type"].as_str().unwrap(),
                seg["blockId"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        running_blocks,
        vec![
            ("thinking", "thinking:llm-1"),
            ("text", "text:llm-1"),
            ("tool_use", "tool:call-1"),
            ("thinking", "thinking:terminal"),
            ("text", "text:terminal"),
        ],
        "running multi-round segments must stay chronological: {}",
        running_turn["projection"]["segments"]
    );

    // Terminal settlement with an unattested whole-document replacement
    // must also succeed and keep the exact same chronological ordering.
    execute(
            &mut database,
            &request(
                "turn.event.record",
                11,
                json!({
                    "attempt_id": attempt_id,
                    "user_id": 11,
                    "task_id": "multi-round-task",
                    "status": "completed",
                    "terminal": true,
                    "settlement": {"outcome": "completed", "cause": "provider_finished", "resumeOptions": []},
                    "event_type": "terminal_settlement",
                    "event_payload": {},
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": 3,
                        "targetRevision": 4,
                        "operations": [
                            {"op": "set", "path": [], "value": round2_payload}
                        ]
                    },
                    "now": 1_400
                }),
                Some("multi-round-terminal"),
            ),
            1_400,
        )
        .unwrap();
    let settled_turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "multi-round-conv",
                "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        1_450,
    )
    .unwrap();
    let settled_blocks: Vec<(&str, &str)> = settled_turn["projection"]["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|seg| {
            (
                seg["type"].as_str().unwrap(),
                seg["blockId"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        settled_blocks,
        vec![
            ("thinking", "thinking:llm-1"),
            ("text", "text:llm-1"),
            ("tool_use", "tool:call-1"),
            ("thinking", "thinking:terminal"),
            ("text", "text:terminal"),
        ],
        "settled multi-round segments must stay chronological: {}",
        settled_turn["projection"]["segments"]
    );
}

/// A slim delta leaves the stored segment mirror intentionally stale; the
/// next structural patch normalizes that baseline, so the replay patch
/// must be rebuilt from the raw wire document rather than reusing the
/// client patch verbatim.
#[test]
fn turn_event_record_rebuilds_replay_patch_after_slim_baseline_drift() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "slim-drift-conversation",
                "user_id": 11,
                "title": "Slim drift",
                "settings": {}
            }),
            Some("slim-drift-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "slim-drift-conversation",
                "user_id": 11,
                "command_id": "slim-drift-pair",
                "input_projection": {"content": "question"},
                "config": {},
                "now": 1_100
            }),
            Some("slim-drift-pair-command"),
        ),
        1_100,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id": attempt_id, "task_id": "slim-drift-task", "user_id": 11}),
            Some("slim-drift-bind"),
        ),
        1_200,
    )
    .unwrap();
    let slim = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "task_id": "slim-drift-task",
                "slim": true,
                "content": "Hello",
                "thinking": "",
                "event_payload": {"phase": null, "updateKind": "delta"},
                "task_event": {
                    "task_id": "slim-drift-task",
                    "sequence": 1,
                    "event": {"type": "delta", "content": "Hello"}
                },
                "now": 1_300
            }),
            Some("slim-drift-live"),
        ),
        1_300,
    )
    .unwrap();
    assert_eq!(slim["applied"], true);
    // turn.attempt.bind already advanced the pair revision 1 -> 2.
    assert_eq!(slim["projection_revision"], 3);
    // Producer baseline after the slim write: terminal text mirror synced
    // to the accumulated content. Its structural patch replaces the seed.
    let structural = execute(
            &mut database,
            &request(
                "turn.event.record",
                11,
                json!({
                    "attempt_id": attempt_id,
                    "user_id": 11,
                    "task_id": "slim-drift-task",
                    "event_type": "projection_updated",
                    "event_payload": {"phase": null, "updateKind": "round_end"},
                    "projection_patch": {
                        "version": 1,
                        "baseRevision": 3,
                        "targetRevision": 4,
                        "operations": [
                            {"op": "set", "path": ["segments", 0, "blockId"], "value": "thinking:terminal"},
                            {"op": "set", "path": ["segments", 0, "deliverable"], "value": false},
                            {"op": "set", "path": ["segments", 0, "text"], "value": "reason"},
                            {"op": "set", "path": ["segments", 0, "type"], "value": "thinking"},
                            {"op": "append", "path": ["segments"], "value": [{
                                "type": "text",
                                "blockId": "text:terminal",
                                "text": "Hello",
                                "deliverable": true,
                                "terminal": true
                            }]},
                            {"op": "set", "path": ["thinking"], "value": "reason"}
                        ]
                    },
                    "projection_segments_stable": true,
                    "task_event": {
                        "task_id": "slim-drift-task",
                        "sequence": 2,
                        "event": {"type": "round_end", "reason": "final"}
                    },
                    "now": 1_400
                }),
                Some("slim-drift-structural"),
            ),
            1_400,
        )
        .unwrap();
    assert_eq!(structural["applied"], true);
    assert_eq!(structural["projection_revision"], 4);
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "slim-drift-conversation",
                "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        1_500,
    )
    .unwrap();
    let replay = execute(
        &mut database,
        &request(
            "turn.events.list",
            11,
            json!({
                "attempt_id": attempt_id,
                "user_id": 11,
                "projection_mode": "patch"
            }),
            None,
        ),
        1_501,
    )
    .unwrap();
    let structural_event = replay.as_array().unwrap().last().unwrap().clone();
    let replay_patch = structural_event["payload"]["projectionPatch"]
        .as_object()
        .unwrap()
        .clone();
    // The wire base after the slim write still has no segment mirror at
    // all: slim writes advance only the two text fields.
    let wire_base = json!({
        "content": "Hello",
        "thinking": "",
        "segments": [],
        "toolRounds": []
    })
    .as_object()
    .unwrap()
    .clone();
    let rebuilt =
        crate::turn_projection_patch::apply_projection_patch(Some(&wire_base), &replay_patch)
            .unwrap();
    assert_eq!(
        Value::Object(rebuilt),
        turn["projection"].clone(),
        "replay from the slim-stale wire base converges on the stored next"
    );
}
