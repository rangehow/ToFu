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

    let pending = normalize_projection_document(&json!({"_translateTaskId": "tr-1"}), 240, 4000);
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

    let batch_pending = normalize_projection_document(&json!({"_igBatchPending": true}), 240, 4000);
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
        let (proj, changed) = projection_with_reference_tool_segments(&turn["projection"], &status);
        if changed {
            turn["projection"] = proj;
        }
        let (pub_turn, r_changed) = turn_without_provider_replay(turn);
        if r_changed {
            *turn = pub_turn;
        }
    }
    let expected_after_imgs =
        turns_with_lazy_legacy_images(&Value::Array(expected_turns), &json!("conv/1"), "scope:1");
    let (expected_final, expected_docs) = turns_with_shared_tool_documents(&expected_after_imgs);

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

#[test]
fn compacted_tool_segment_removes_stale_model_content_and_rolled_back_avoids_reserved_block_ids() {
    let seg: Map<String, Value> = serde_json::from_value(json!({
        "type": "tool_use",
        "id": "call-1",
        "name": "read_file",
        "result": {
            "content": "full raw content",
            "modelContent": "stale uncompacted model content"
        }
    }))
    .unwrap();
    let rounds = json!([
        {
            "toolCallId": "call-1",
            "toolName": "read_file",
            "compactionLayer": "L1",
            "toolContent": "compacted summary",
            "result": {"content": "compacted summary"}
        }
    ]);
    let synced = synchronize_compacted_tool_segment_results(vec![seg], Some(&rounds));
    assert_eq!(synced[0]["result"]["content"], json!("compacted summary"));
    assert!(
        synced[0]["result"].get("modelContent").is_none(),
        "stale modelContent must be removed when compacted round omits it: {:?}",
        synced[0]
    );

    // Duplicate blockIds in `segments` and `rolledBack` must skip already-used `~N`
    // IDs and produce strictly unique blockIds across all emitted blocks.
    let prepared = stable_segments_prepare(
        &json!({
            "content": "three",
            "segments": [
                {"type": "text", "blockId": "seg", "text": "one"},
                {"type": "text", "blockId": "seg~2", "text": "two"},
                {"type": "text", "blockId": "seg", "text": "three", "terminal": true, "deliverable": true}
            ],
            "rolledBack": [
                {"blockId": "rb", "content": "r1"},
                {"blockId": "rb~2", "content": "r2"},
                {"blockId": "rb", "content": "r3"}
            ]
        }),
        "assistant",
        "completed",
        false,
    );
    let normalized = &prepared["projection"];
    let seg_ids: Vec<&str> = normalized["segments"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["blockId"].as_str())
        .collect();
    assert_eq!(seg_ids, vec!["seg", "seg~2", "seg~3"]);
    let rb_ids: Vec<&str> = normalized["rolledBack"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["blockId"].as_str())
        .collect();
    assert_eq!(rb_ids, vec!["rb", "rb~2", "rb~3"]);
}
