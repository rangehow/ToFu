//! Cross-module pure-Rust behavioral workflows exercising `tofu_turn_lifecycle`
//! across task boards, commitments, task history, deliverables, review loops,
//! continuation rendering, projection/steer protection, and diagnostic recovery.

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use tofu_turn_lifecycle::{
    commitments, continuation, deliverables, diagnostic, domain_batch2_ops, error, progress,
    projection, restart_session, review_loops, search_title, task_history,
};

#[test]
fn board_commitments_history_and_deliverables_end_to_end_workflow() {
    let scope = json!({"owner": 7, "projectPath": "/workspace/app", "coordinatorId": "coord-1", "bindingRevision": 1});
    let due_v1 = "2026-12-10T12:00:00Z";
    let due_v2 = "2026-12-12T12:00:00Z";
    let now_s = (commitments::due_ms(&json!(due_v1)).unwrap() as f64 / 1000.0) - 3600.0;

    // 1. Create initial board with a future commitment and validate + merge receipts.
    let req1 = json!({
        "summary": "Ship Q4 release",
        "tasks": [
            {"title": "Draft API spec", "status": "in_progress", "due": due_v1},
            {"title": "Prepare deck", "status": "pending", "blocker": {"kind": "next_action", "action": "build slides"}}
        ]
    });
    let b1_base = progress::board_from_update(&Value::Null, &req1).unwrap();
    assert_eq!(
        commitments::check_commitments(&Value::Null, &req1, now_s),
        Ok(())
    );
    let r1 =
        commitments::merge_commitments(&Value::Null, &req1, &json!([]), (now_s * 1000.0) as i64)
            .unwrap();
    assert_eq!(r1[0]["slips"], 0);
    assert_eq!(r1[0]["state"], "open");

    // 2. Patch board: slip commitment due, rename via replacement while preserving identity,
    //    and complete "Prepare deck".
    let req2 = json!({
        "summary": "Ship Q4 release",
        "tasks": [
            {"title": "Finalize API spec", "status": "completed", "due": due_v2, "progress": "Spec frozen"},
            {"title": "Prepare deck", "status": "completed", "progress": "Deck ready"}
        ]
    });
    // Replacing a task with an open commitment requires keeping or closing its title.
    let mut b1 = b1_base.clone();
    b1["revision"] = json!(1);
    b1["updatedAt"] = json!(1000);
    let mut b2 = req2.clone();
    b2["revision"] = json!(2);
    b2["updatedAt"] = json!(2000);

    let (records, keys) = task_history::fold_boards(&scope, &[b1, b2]).unwrap();
    let keys = keys.unwrap();
    // Single-edit rename preserves the original title_key and records formerTitles.
    assert_eq!(keys[0], task_history::title_key("Draft API spec"));
    assert_eq!(records[&keys[0]]["formerTitles"], json!(["Draft API spec"]));
    assert_eq!(records[&keys[0]]["status"], "completed");

    // 3. Resolve report tasks using the former title and project deliverables with pagination.
    let history_entries: Vec<Value> = keys
        .iter()
        .map(|k| {
            task_history::build_history_entry(&records[k], None, Some(&records[k]), 2500).unwrap()
        })
        .collect();
    let (linked_tasks, missing) =
        task_history::resolve_report_tasks_pure(&history_entries, &["Draft API spec".to_owned()]);
    assert!(missing.is_empty());
    assert_eq!(linked_tasks.len(), 1);
    assert_eq!(linked_tasks[0]["key"], keys[0]);

    let report_turn = json!({
        "turnId": "turn-report-1",
        "conversationId": "coord-1",
        "ordinal": 5,
        "kind": "coordinator_report.delivery",
        "actor": "assistant",
        "createdAt": 3000,
        "projection": {"content": "API spec shipped\n\nAll contracts verified"}
    });
    let report = deliverables::report_item(
        &report_turn,
        "/workspace/app",
        &[],
        &[],
        &["delivery".to_owned()],
        120,
        400,
    );
    let mut links = Map::new();
    links.insert("turn-report-1".to_owned(), Value::Array(linked_tasks));
    let artifacts = vec![json!({
        "id": "art-deck",
        "source": "response_file",
        "meta": {"responseFile": {"filename": "q4.pptx"}},
        "created_at": 1500
    })];
    let finalized = deliverables::finalize_deliverables_projection(
        "coord-1",
        "/workspace/app",
        vec![report],
        &Map::new(),
        &links,
        &history_entries,
        &artifacts,
        &Map::new(),
        120,
        400,
    );
    // Report covers keys[0], so only keys[1] gets a completion item, plus standalone deck artifact.
    let ids: Vec<&str> = finalized
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "report:turn-report-1",
            &format!("completion:{}", keys[1]),
            "artifact:art-deck"
        ]
    );
    let page1 = deliverables::paginate_deliverables(
        "coord-1",
        "/workspace/app",
        finalized.clone(),
        &history_entries,
        None,
        None,
        2,
    );
    assert_eq!(page1["items"].as_array().unwrap().len(), 2);
    let after = deliverables::validate_deliverables_query(&Value::Null, &page1["nextCursor"])
        .unwrap()
        .unwrap();
    let page2 = deliverables::paginate_deliverables(
        "coord-1",
        "/workspace/app",
        finalized,
        &history_entries,
        None,
        Some(after),
        2,
    );
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["items"][0]["kind"], "deck");
    assert!(page2["nextCursor"].is_null());
}

#[test]
fn review_loop_continuation_and_restart_safety_workflow() {
    let spec = review_loops::validate_spec(&json!({
        "subject": "Verify storage CAS invariants",
        "reviewers": [
            {"role": "correctness"},
            {"role": "custom", "focus": "crash consistency"}
        ]
    }))
    .unwrap();
    assert_eq!(spec["reviewers"].as_array().unwrap().len(), 2);

    // Round 1 fails on correctness; round 2 repeats identical finding -> impasse escalates.
    let verdict_raw = "Found missing CAS check.\n**REVIEW_VERDICT**: `FAIL`";
    assert_eq!(
        review_loops::reviewer_verdict(verdict_raw).as_deref(),
        Some("fail")
    );
    let r1 = json!({
        "reviewers": [
            {"label": "correctness", "verdict": "fail", "findings": "missing CAS check"},
            {"label": "custom2", "verdict": "pass"}
        ]
    });
    let r2_decision = review_loops::evaluate_review_round_verdicts_with_history(
        &[
            json!({"label": "correctness", "verdict": "fail", "findings": "missing CAS check"}),
            json!({"label": "custom2", "verdict": "pass"}),
        ],
        &HashMap::new(),
        &HashMap::new(),
        2,
        Some(&r1),
    );
    assert_eq!(r2_decision["decision"], "impasse");

    // Render continuation with pending loop + worker and round-trip subject extraction.
    let loop_id = review_loops::loop_id_for("deleg-1");
    let rendered = domain_batch2_ops::render_continuation_sections(&json!({
        "tasks": [{"key": "0123456789abcdef0123456789abcdef", "title": "Harden CAS", "status": "in_progress"}],
        "loops": [{"loop_id": loop_id, "status": "reviewing", "round": 2, "workers": [{"assignment_id": "w1"}], "title": "CAS audit"}],
        "workers": [["w1", "needs_review", "Harden CAS"]]
    }));
    let subject = continuation::continuation_context_subject(&rendered).unwrap();
    assert!(subject.contains("Harden CAS"));

    // Restart guards distinguish storm vs manual shutdown vs repeated drain timeouts.
    let storm = restart_session::pause_reason(&json!({"restart_storm": true})).unwrap();
    assert_eq!(storm["guard"], "restart_storm");
    let drain = restart_session::pause_reason(&json!({"drain_timeout_repeat": true})).unwrap();
    assert_eq!(drain["guard"], "drain_timeout_repeat");
}

#[test]
fn projection_steer_authority_terminalization_and_title_pipeline_workflow() {
    // 1. Fold task projection with out-of-order batch failures + forged steer author stripped.
    let prev = json!({
        "content": "initial",
        "toolRounds": [{"attemptId": "a1", "taskId": "t1", "toolCallId": "c1", "roundNum": 1, "status": "running"}],
        "_userSteerInjects": [{"blockId": "s1", "deliveryState": "delivered", "author": {"turnId": "t-human"}}]
    });
    let task = json!({
        "_attemptId": "a1",
        "id": "t1",
        "content": "updated",
        "_userSteerInjects": [{"blockId": "s1", "deliveryState": "pending", "author": {"forged": true}}]
    });
    let ev = json!({"type": "tool_progress", "toolCallId": "c1", "roundNum": 1, "batchTotal": 3, "batchDone": 2, "batchOk": false});
    let base = projection::task_projection_base_pure(
        &task,
        &prev,
        Some(&ev),
        false,
        prev["toolRounds"].as_array().unwrap(),
    );
    let mut folded = projection::task_projection_tail_pure(&base, &task, &prev, Some(&ev), None);
    assert_eq!(folded["toolRounds"][0]["_batchDone"], 2);
    assert_eq!(folded["toolRounds"][0]["_batchFailed"], 1);
    assert_eq!(folded["_userSteerInjects"][0]["deliveryState"], "delivered");
    assert_eq!(
        folded["_userSteerInjects"][0]["author"],
        json!({"turnId": "t-human"})
    );

    // 2. Restore projection after crash: runtime keys removed & running tool rounds aborted.
    folded["isStreaming"] = json!(true);
    folded["activeTaskId"] = json!("t1");
    diagnostic::terminalize_restored_projection(&mut folded);
    assert!(folded.get("isStreaming").is_none());
    assert!(folded.get("activeTaskId").is_none());
    assert_eq!(folded["toolRounds"][0]["status"], "aborted");

    // 3. Frame overflow classification + title cleaning + search text indexing.
    assert!(projection::is_frame_overflow_error(
        "database_protocol_error",
        "frame exceeds the size limit"
    ));
    let msgs = json!([
        {"role": "user", "content": "<notranslate>Rust</notranslate> projection recovery"},
        {"role": "assistant", "content": folded["content"]}
    ]);
    assert_eq!(
        search_title::build_search_text(&msgs),
        "<notranslate>Rust</notranslate> projection recovery\nupdated"
    );
    assert_eq!(
        search_title::clean_title("Title: \"Rust projection recovery\""),
        "Rust projection recovery"
    );
    assert_eq!(
        progress::check_task_reasons(&[json!({"title": "X", "status": "completed", "reason": "bad"})]),
        Err(error::value(
            "task 'X': reason is only for pending (a note beside its blocker) or cancelled (why it stopped), or `verified-free: <reason>` for a completed row without other evidence"
        ))
    );
}
