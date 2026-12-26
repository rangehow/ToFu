use super::*;

fn legacy_command_id(identity: &StorageIdentity, operation: &str, input: &Value) -> String {
    let bytes = serde_json::to_vec(&json!([
        identity.owner_user_id,
        identity.conversation_id,
        identity.task_id,
        identity.turn_id,
        identity.attempt_id,
        operation,
        input,
    ]))
    .expect("JSON values serialize");
    format!("engine:{}:{:x}", identity.attempt_id, Sha256::digest(bytes))
}

#[test]
fn streaming_command_id_matches_legacy_sha256_bit_for_bit() {
    let identity = StorageIdentity {
        owner_user_id: 42,
        conversation_id: "conv-stream-\"quote\"-é-🚀".into(),
        task_id: "task\\slash/id".into(),
        turn_id: "turn-99".into(),
        attempt_id: "att-7".into(),
    };
    let large_post: Vec<Value> = (0..64)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 { "assistant" } else { "tool" },
                "content": format!("line {i}: unicode=中文\n\t\"escaped\"\\path"),
                "index": i,
                "ok": i % 3 != 0,
                "ratio": 0.25 * (i as f64),
                "meta": Value::Null,
            })
        })
        .collect();
    let payloads = [
        json!({}),
        json!({"empty": [], "nested": {"a": 1, "b": true, "c": null}}),
        json!({
            "archive_id": "arch-1",
            "archive_scope": "",
            "user_id": 42,
            "summary": "",
            "tokens_after": 0,
            "msgs_after": large_post.len(),
            "receipt": {
                "status": "completed",
                "turnId": "turn-99",
                "attemptId": "att-7",
                "resumeWitness": {"version": 1, "toolRoundCount": 32}
            },
            "post_messages": large_post,
        }),
    ];
    for (idx, payload) in payloads.iter().enumerate() {
        let op = if idx == 2 {
            "compaction_archive.update_summary"
        } else {
            "turn.event.record"
        };
        let legacy = legacy_command_id(&identity, op, payload);
        let streamed = streaming_command_id(&identity, op, payload);
        assert_eq!(
            streamed, legacy,
            "streaming SHA-256 command_id diverged on payload #{idx}"
        );
    }
}

#[test]
fn plan_turn_event_batch_chunks_splits_oversized_batches_proactively() {
    let budget = EventBatchBudget {
        max_carried_bytes: CONTRACTED_TOFUDB_MAX_CARRIED_PAYLOAD_BYTES
            - CONTRACTED_TOFUDB_TRANSACTION_HEADROOM_BYTES,
        event_envelope_bytes: 8,
        stream_segment_header_bytes: 64,
        stream_event_header_bytes: 32,
        metadata_base_bytes: 256,
        metadata_task_id_copies: 4,
        metadata_type_copies: 2,
    };

    // 1. Small batch stays in a single chunk.
    let small: Vec<Value> = (0..5)
        .map(|i| json!({"type": "delta", "content": format!("chunk-{i}")}))
        .collect();
    assert_eq!(
        plan_turn_event_batch_chunks_with_budget(&small, budget, "task-1"),
        vec![0..5]
    );

    // 2. Multi-event batch exceeding 1.5 MiB ordinary-commit limit splits proactively in FIFO order.
    let medium_body = "x".repeat(600 * 1024);
    let medium: Vec<Value> = (0..4)
        .map(|_| json!({"type": "tool_complete", "toolContent": medium_body}))
        .collect();
    let ranges = plan_turn_event_batch_chunks_with_budget(&medium, budget, "task-1");
    assert_eq!(
        ranges,
        vec![0..2, 2..4],
        "4x600KiB must split into 2x2 chunks"
    );
    for r in &ranges {
        let sum: usize = medium[r.clone()]
            .iter()
            .map(|ev| budget.event_cost(ev, "task-1"))
            .sum();
        assert!(sum <= budget.max_carried_bytes);
    }

    // 3. Single oversized event (> 1.5 MiB) is isolated into its own 1-event chunk
    //    so it submits alone via `turn.event.record` without dragging neighbors into refusal.
    let huge_body = "y".repeat(budget.max_carried_bytes + 64 * 1024);
    let mixed = vec![
        json!({"type": "delta", "content": "before"}),
        json!({"type": "tool_complete", "toolContent": huge_body}),
        json!({"type": "delta", "content": "after"}),
    ];
    assert_eq!(
        plan_turn_event_batch_chunks_with_budget(&mixed, budget, "task-1"),
        vec![0..1, 1..2, 2..3]
    );
}
