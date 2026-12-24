use super::*;

#[test]
fn slim_terminal_strips_replay_ciphertext_dedupes_segments_and_compacts_api_rounds() {
    let mut projection = json!({
        "content": "Final answer",
        "thinking": "Reasoning summary",
        "toolRounds": [{
            "toolCallId": "call_1",
            "toolName": "read_file",
            "toolArgs": "{\"path\":\"a.rs\"}",
            "toolContent": "file body content",
            "status": "done",
            "_responsesItems": [{"encrypted_content": "gAAAAABr_huge_blob"}],
            "_anthropicContentBlocks": [{"type": "thinking", "signature": "sig"}],
            "thinkingSignature": "sig2",
            "results": [{"badge": "ok", "conversationSearch": {"items": [1, 2, 3]}}]
        }],
        "segments": [
            {"type": "thinking", "text": "step", "signature": "sig3"},
            {
                "type": "tool_use",
                "id": "call_1",
                "name": "read_file",
                "input": "{\"path\":\"a.rs\"}",
                "result": {"status": "done", "content": "file body content"}
            },
            {"type": "text", "text": "Final answer", "terminal": true, "deliverable": true}
        ],
        "apiRounds": [{
            "round": 1,
            "model": "claude-sonnet-4-5",
            "providerId": "anthropic",
            "usageReceiptId": "rcpt_1",
            "promptAdmission": {"tokens": 120000, "details": ["huge"]},
            "cacheBreak": {"reason": "none"},
            "toolCalls": [{"name": "read_file"}],
            "cost": {
                "costUsd": 0.05,
                "inputTokens": 1000,
                "pricingSnapshot": {"rates": {"input": 3, "output": 15}}
            },
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "trace_id": "tr_1",
                "_reasoning_resolution": {"actualMode": "exact", "actualValue": "high"},
                "_dispatch": {"huge": "debug"},
                "_cache_exchange": {"huge": "debug"}
            }
        }],
        "timingTrace": {
            "version": 1,
            "taskId": "task-1",
            "status": "completed",
            "running": false,
            "clockSource": "server-monotonic",
            "coverage": "full",
            "tStart": 1000,
            "tEnd": 2500,
            "totalMs": 1500,
            "clientObservations": [{"observationId": "obs-1"}],
            "statusHistory": [{"status": "running"}],
            "spans": [
                {"kind": "llm", "status": "done", "tStart": 1000, "tEnd": 2000},
                {"kind": "compaction", "status": "done", "tStart": 2000, "tEnd": 2200}
            ]
        }
    })
    .as_object()
    .unwrap()
    .clone();

    let term_stats = slim_terminal_projection(&mut projection);
    assert!(term_stats.changed);
    assert_eq!(term_stats.stripped_provider_replay_fields, 4);
    assert_eq!(term_stats.deduplicated_segment_fields, 2);
    assert_eq!(term_stats.compacted_api_rounds, 1);

    // Provider replay fields gone; canonical toolArgs & toolContent preserved.
    let r0 = &projection["toolRounds"][0];
    assert!(r0.get("_responsesItems").is_none());
    assert!(r0.get("_anthropicContentBlocks").is_none());
    assert!(r0.get("thinkingSignature").is_none());
    assert_eq!(r0["toolContent"], "file body content");
    assert_eq!(r0["toolArgs"], "{\"path\":\"a.rs\"}");

    // Segment deduplicated while `result` stays a valid JSON object.
    let seg_think = &projection["segments"][0];
    assert!(seg_think.get("signature").is_none());
    let seg_tool = &projection["segments"][1];
    assert!(seg_tool.get("input").is_none());
    assert!(seg_tool["result"].is_object());
    assert_eq!(seg_tool["result"]["status"], "done");
    assert!(seg_tool["result"].get("content").is_none());

    // `apiRounds` preserves billing, trace_id, and `_reasoning_resolution`, drops debug bloat.
    let a0 = &projection["apiRounds"][0];
    assert!(a0.get("promptAdmission").is_none());
    assert!(a0.get("cacheBreak").is_none());
    assert!(a0.get("toolCalls").is_none());
    assert!(a0["cost"].get("pricingSnapshot").is_none());
    assert_eq!(a0["cost"]["costUsd"], 0.05);
    assert_eq!(a0["usage"]["prompt_tokens"], 1000);
    assert_eq!(a0["usage"]["trace_id"], "tr_1");
    assert_eq!(a0["usage"]["_reasoning_resolution"]["actualValue"], "high");
    assert!(a0["usage"].get("_dispatch").is_none());
    assert!(a0["usage"].get("_cache_exchange").is_none());

    // Terminal slimming keeps `timingTrace.clientObservations` intact for live diagnostics.
    assert_eq!(
        projection["timingTrace"]["clientObservations"][0]["observationId"],
        "obs-1"
    );

    // Archived slimming compacts `timingTrace` (preserving compaction spans + duration)
    // and strips bloated `results` payload dumps while keeping UI badge metadata.
    let arch_stats = slim_archived_turn_projection(&mut projection);
    assert!(arch_stats.changed);
    assert!(arch_stats.compacted_timing_trace);
    assert_eq!(arch_stats.compacted_tool_results, 1);
    assert!(projection["timingTrace"]
        .get("clientObservations")
        .is_none());
    assert!(projection["timingTrace"].get("statusHistory").is_none());
    assert_eq!(projection["timingTrace"]["totalMs"], 1500);
    assert_eq!(
        projection["timingTrace"]["spans"].as_array().unwrap().len(),
        1
    );
    assert_eq!(projection["timingTrace"]["spans"][0]["kind"], "compaction");
    assert_eq!(projection["toolRounds"][0]["results"][0]["badge"], "ok");
    assert!(projection["toolRounds"][0]["results"][0]
        .get("conversationSearch")
        .is_none());

    // Idempotency: a second pass reports zero changes.
    let again = slim_archived_turn_projection(&mut projection);
    assert!(!again.changed);
}

#[test]
fn slim_conversation_storage_slims_turns_and_archives_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
    let tenant = 1u64;
    let owner = 1u64;
    let conv_id = "conv-slim-e2e";

    // 1. Create conversation header.
    let mut tx = db.begin_with_identity_claim_scopes(tenant, owner).unwrap();
    crate::conversation_header::create(
        &db,
        &mut tx,
        &crate::conversation_header::CreateRequest {
            conversation_id: conv_id.to_owned(),
            title: "Slim E2E".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            committed_at_ms: 1_000,
        },
    )
    .unwrap();
    db.commit(tx).unwrap();

    // 2. Write a settled Turn with legacy bloat (provider ciphertext, duplicate
    //    segment payloads, verbose apiRounds, and timingTrace clientObservations).
    let huge_blob = "X".repeat(8_192);
    let bloated_turn = json!({
        "conversationId": conv_id,
        "turnId": "turn-1",
        "laneId": "main",
        "ordinal": 1,
        "actor": "assistant",
        "kind": "reply",
        "status": "completed",
        "projectionRevision": 7,
        "updatedAt": 2_000,
        "projection": {
            "content": "Visible final answer",
            "toolRounds": [{
                "toolCallId": "call_1",
                "toolName": "read_file",
                "toolArgs": "{\"path\":\"src/lib.rs\"}",
                "toolContent": huge_blob,
                "status": "done",
                "_responsesItems": [{"encrypted_content": "Y".repeat(4_096)}],
                "results": [{"badge": "ok", "rawPayload": "Z".repeat(2_048)}]
            }],
            "segments": [{
                "type": "tool_use",
                "id": "call_1",
                "name": "read_file",
                "input": "{\"path\":\"src/lib.rs\"}",
                "result": {"status": "done", "content": huge_blob}
            }],
            "apiRounds": [{
                "round": 1,
                "model": "claude-sonnet-4-5",
                "promptAdmission": {"huge": "W".repeat(2_048)},
                "cost": {"costUsd": 0.12, "pricingSnapshot": {"input": 3}},
                "usage": {
                    "prompt_tokens": 500,
                    "completion_tokens": 100,
                    "_dispatch": {"trace": "Q".repeat(2_048)},
                    "_reasoning_resolution": {"actualMode": "exact", "actualValue": "high"}
                }
            }],
            "timingTrace": {
                "version": 1,
                "totalMs": 900,
                "clientObservations": [{"id": "obs-1", "raw": "P".repeat(1_024)}],
                "statusHistory": [{"status": "running"}],
                "spans": [
                    {"kind": "llm", "tStart": 0, "tEnd": 800},
                    {"kind": "compaction", "tStart": 800, "tEnd": 900}
                ]
            }
        }
    });
    let mut tx = db.begin_with_identity_claim_scopes(tenant, owner).unwrap();
    let turn_key = crate::turn::keys_and_indexes::turn_key(&tx, conv_id, "turn-1").unwrap();
    let logical_key = crate::turn::keys_and_indexes::turn_logical_key(conv_id, "turn-1");
    crate::turn::metadata_summary::put_document(
        &db,
        &mut tx,
        crate::versioned_document::PutRequest {
            key: turn_key.clone(),
            namespace: crate::turn::keys_and_indexes::DOCUMENT_IDENTITY.to_owned(),
            logical_key,
            value_json: serde_json::to_vec(&bloated_turn).unwrap(),
            expected_version: None,
            updated_at_ms: 2_000,
        },
        MAX_TURN_SNAPSHOT_BYTES,
    )
    .unwrap();
    let staged = db.entity_get(&mut tx, &turn_key).unwrap().unwrap();
    crate::turn::keys_and_indexes::store_changed_lane_turn(
        &db, &mut tx, conv_id, "main", 1, staged,
    )
    .unwrap();

    // 3. Create two legacy bloated compaction archives: arch-1 (superseded)
    //    and arch-2 (latest active completed). Slimming should strip `messages`
    //    on both, delete superseded `post_messages` on arch-1, and preserve
    //    latest active `post_messages` on arch-2 along with both summaries.
    for (aid, ts) in [("arch-1", 2_500u64), ("arch-2", 3_500u64)] {
        crate::compaction_archive::create(
            &db,
            &mut tx,
            &crate::compaction_archive::CreateRequest {
                archive_id: aid.to_owned(),
                conversation_id: conv_id.to_owned(),
                archive_scope: String::new(),
                messages_json: serde_json::to_vec(
                    &json!([{"role": "user", "content": "M".repeat(4_096)}]),
                )
                .unwrap(),
                summary: format!("Summary for {aid}"),
                receipt_json: serde_json::to_vec(&json!({"status": "completed"})).unwrap(),
                trigger: "auto".to_owned(),
                task_id: String::new(),
                round_num: 1,
                model: "claude-sonnet-4-5".to_owned(),
                tokens_before: 80_000,
                tokens_after: 12_000,
                msgs_before: 120,
                msgs_after: 18,
                reason: "budget".to_owned(),
                created_at_ms: ts,
                committed_at_ms: ts,
            },
        )
        .unwrap();
        crate::compaction_archive::update_summary(
            &db,
            &mut tx,
            &crate::compaction_archive::UpdateSummaryRequest {
                archive_id: aid.to_owned(),
                archive_scope: String::new(),
                summary: format!("Preserved archive summary {aid}"),
                tokens_after: 12_000,
                msgs_after: 18,
                receipt_json: Some(serde_json::to_vec(&json!({"status": "completed"})).unwrap()),
                post_messages_json: Some(
                    serde_json::to_vec(
                        &json!([{"role": "assistant", "content": "A".repeat(2_048)}]),
                    )
                    .unwrap(),
                ),
                committed_at_ms: ts + 100,
            },
        )
        .unwrap();
    }
    db.commit(tx).unwrap();

    // Dry-run reports exact savings without mutating storage.
    let plan = db
        .slim_conversation_storage(tenant, owner, Some(conv_id), false)
        .unwrap();
    assert!(!plan.executed);
    assert_eq!(plan.conversations_scanned, 1);
    assert_eq!(plan.turns_scanned, 1);
    assert_eq!(plan.turns_slimmed, 1);
    assert!(plan.turn_bytes_reclaimed > 14_000);
    assert_eq!(plan.archives_scanned, 2);
    assert_eq!(plan.archives_slimmed, 2);
    assert!(plan.archive_bytes_reclaimed > 10_000);

    // Execute rewrites both Turn + Archives durably.
    let exec = db
        .slim_conversation_storage(tenant, owner, None, true)
        .unwrap();
    assert!(exec.executed);
    assert_eq!(exec.turns_slimmed, 1);
    assert_eq!(exec.archives_slimmed, 2);
    assert_eq!(exec.turn_bytes_reclaimed, plan.turn_bytes_reclaimed);
    assert_eq!(exec.archive_bytes_reclaimed, plan.archive_bytes_reclaimed);

    // Verify visible Turn content, billing usage, compaction span, and lane index survive.
    let mut verify_tx = db.begin(tenant, owner).unwrap();
    let lane_key =
        crate::turn::keys_and_indexes::lane_index_key(&verify_tx, conv_id, "main", 1).unwrap();
    let lane_raw = db.entity_get(&mut verify_tx, &lane_key).unwrap().unwrap();
    let (_, lane_doc, _) =
        crate::versioned_document::materialize_stored_document_value_and_bytes_bounded(
            &db,
            tenant,
            owner,
            &lane_raw,
            crate::turn::keys_and_indexes::DOCUMENT_IDENTITY,
            MAX_TURN_SNAPSHOT_BYTES,
        )
        .unwrap();
    assert_eq!(lane_doc["projectionRevision"], 7);
    assert_eq!(lane_doc["projection"]["content"], "Visible final answer");
    assert_eq!(
        lane_doc["projection"]["toolRounds"][0]["toolContent"],
        huge_blob
    );
    assert!(lane_doc["projection"]["toolRounds"][0]
        .get("_responsesItems")
        .is_none());
    assert_eq!(
        lane_doc["projection"]["apiRounds"][0]["cost"]["costUsd"],
        0.12
    );
    assert_eq!(
        lane_doc["projection"]["apiRounds"][0]["usage"]["_reasoning_resolution"]["actualValue"],
        "high"
    );
    assert_eq!(
        lane_doc["projection"]["timingTrace"]["spans"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Verify archive summaries, receipts, counts, and latest active post_messages survive
    // while superseded post_messages and all raw pre-compaction messages are reclaimed.
    let arch1_bytes = crate::compaction_archive::get(
        &db,
        &mut verify_tx,
        &crate::compaction_archive::GetRequest {
            conversation_id: conv_id.to_owned(),
            archive_id: "arch-1".to_owned(),
            archive_scope: String::new(),
            include_messages: true,
            include_post_messages: true,
        },
    )
    .unwrap()
    .unwrap();
    let arch1: Value = serde_json::from_slice(&arch1_bytes).unwrap();
    assert_eq!(
        arch1["archive"]["summary"],
        "Preserved archive summary arch-1"
    );
    assert_eq!(arch1["archive"]["msgsBefore"], 120);
    assert_eq!(arch1["archive"]["tokensBefore"], 80_000);
    assert_eq!(arch1["messages"], json!([]));
    assert!(arch1["postMessages"].is_null());

    let arch2_bytes = crate::compaction_archive::get(
        &db,
        &mut verify_tx,
        &crate::compaction_archive::GetRequest {
            conversation_id: conv_id.to_owned(),
            archive_id: "arch-2".to_owned(),
            archive_scope: String::new(),
            include_messages: true,
            include_post_messages: true,
        },
    )
    .unwrap()
    .unwrap();
    let arch2: Value = serde_json::from_slice(&arch2_bytes).unwrap();
    assert_eq!(
        arch2["archive"]["summary"],
        "Preserved archive summary arch-2"
    );
    assert_eq!(arch2["messages"], json!([]));
    assert!(arch2["postMessages"].is_array());
    drop(verify_tx);

    // Second execute pass is completely idempotent.
    let second = db
        .slim_conversation_storage(tenant, owner, Some(conv_id), true)
        .unwrap();
    assert_eq!(second.turns_slimmed, 0);
    assert_eq!(second.archives_slimmed, 0);
    assert_eq!(second.turn_bytes_reclaimed, 0);
    assert_eq!(second.archive_bytes_reclaimed, 0);
}
