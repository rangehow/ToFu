//! Storage-backed specifications for the eight unified-ledger operations.
//! Every test opens a real authority in a temporary directory and commits
//! through `AuthorityDatabase::commit`, so the invariants hold for the same
//! code path the engine drives.

use super::*;
use crate::authority::AuthorityDatabase;
use crate::turn::reconcile_watermarks::POLICY_CODING_REACT;

const TENANT: u64 = 7;
const OWNER: u64 = 11;

fn owner(frame: u64) -> LedgerOwner {
    LedgerOwner {
        owner_user_id: OWNER,
        conversation_id: "conv-ledger".to_owned(),
        frame_id: FrameId(frame),
    }
}

fn user(text: &str) -> IncomingSpan {
    IncomingSpan {
        role: SpanRole::User,
        content_text: text.to_owned(),
        is_meta: false,
        images: Vec::new(),
        videos: Vec::new(),
        reasoning_blocks: Vec::new(),
        tool_calls: Vec::new(),
        tool_arguments_json: None,
        l0_recalled_attachment: None,
    }
}

fn assistant(text: &str) -> IncomingSpan {
    IncomingSpan {
        role: SpanRole::Assistant,
        content_text: text.to_owned(),
        is_meta: false,
        images: Vec::new(),
        videos: Vec::new(),
        reasoning_blocks: Vec::new(),
        tool_calls: Vec::new(),
        tool_arguments_json: None,
        l0_recalled_attachment: None,
    }
}

fn tool_result(tool_name: &str, arguments: &str, content: &str, is_error: bool) -> IncomingSpan {
    IncomingSpan {
        role: SpanRole::ToolResult {
            tool_call_id: format!("call-{tool_name}"),
            tool_name: tool_name.to_owned(),
            is_error,
        },
        content_text: content.to_owned(),
        is_meta: false,
        images: Vec::new(),
        videos: Vec::new(),
        reasoning_blocks: Vec::new(),
        tool_calls: Vec::new(),
        tool_arguments_json: Some(arguments.to_owned()),
        l0_recalled_attachment: None,
    }
}

fn append(frame: u64, spans: Vec<IncomingSpan>, b_hist: u32) -> LedgerOp {
    LedgerOp::AppendGroup(AppendGroupRequest {
        owner: owner(frame),
        turn_group_id: None,
        created_at_ms: 1,
        spans,
        b_hist_tokens: b_hist,
        policy: POLICY_CODING_REACT,
    })
}

fn compile(frame: u64, mode: CompileMode) -> LedgerOp {
    LedgerOp::CompileView(CompileViewRequest {
        owner: owner(frame),
        mode,
        system_prompt: "SYS".to_owned(),
    })
}

fn execute(database: &mut AuthorityDatabase, op: &LedgerOp) -> io::Result<Value> {
    let mut transaction = database.begin(TENANT, OWNER)?;
    let value = op.execute(database, &mut transaction)?;
    database.commit(transaction)?;
    Ok(value)
}

/// The semantic authority admits identity-claim namespaces for commands that
/// mirror into the compaction archive; the storage-level test opens the same
/// scopes explicitly.
fn execute_with_identity_scopes(
    database: &mut AuthorityDatabase,
    op: &LedgerOp,
) -> io::Result<Value> {
    let mut transaction = database.begin_with_identity_claim_scopes(TENANT, OWNER)?;
    let value = op.execute(database, &mut transaction)?;
    database.commit(transaction)?;
    Ok(value)
}

fn read(database: &mut AuthorityDatabase, op: &LedgerOp) -> io::Result<Value> {
    let mut transaction = database.begin(TENANT, OWNER)?;
    op.execute(database, &mut transaction)
}

fn messages(view: &Value) -> &[Value] {
    view["messages"].as_array().expect("view messages")
}

fn message_text(message: &Value) -> &str {
    match message.get("kind").and_then(Value::as_str) {
        Some("system" | "user") => message["content"].as_str().unwrap_or(""),
        Some("assistant") => message["content"].as_str().unwrap_or(""),
        Some("tool_result") => message["content"].as_str().unwrap_or(""),
        other => panic!("unexpected message kind {other:?}"),
    }
}

fn all_text(view: &Value) -> String {
    messages(view)
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn reset(database: &mut AuthorityDatabase, frame: u64) -> io::Result<u64> {
    let mut transaction = database.begin_with_identity_claim_scopes(TENANT, OWNER)?;
    let removed = reset_frame(database, &mut transaction, &owner(frame), 2)?;
    database.commit(transaction)?;
    Ok(removed)
}

fn create_conversation(database: &mut AuthorityDatabase) {
    let mut transaction = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    crate::conversation_header::create(
        database,
        &mut transaction,
        &crate::conversation_header::CreateRequest {
            conversation_id: "conv-ledger".to_owned(),
            title: "Ledger fixture".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: 1,
            updated_at_ms: 1,
            committed_at_ms: 1,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();
}

#[test]
fn reset_frame_retires_every_derived_row_and_matches_a_fresh_frame() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &append(
            0,
            vec![
                user("replaced tomato prompt"),
                assistant("discarded basil reply"),
            ],
            100_000,
        ),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
            owner: owner(0),
            key: "style".to_owned(),
            value: Some("compact".to_owned()),
            updated_by_seq: 1,
        }),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::SettleColdResume,
            created_at_ms: 1,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let before = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&before).contains("replaced tomato prompt"));
    assert!(all_text(&before).contains("discarded basil reply"));
    assert!(all_text(&before).contains("style = compact"));

    assert_eq!(reset(&mut database, 0).unwrap(), 0);
    // A retried rewrite boundary must observe the same fresh frame.
    assert_eq!(reset(&mut database, 0).unwrap(), 0);

    let after = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert_eq!(messages(&after).len(), 1, "only the system layer remains");
    assert!(!all_text(&after).contains("style = compact"));
    let recall = read(
        &mut database,
        &LedgerOp::RecallSpan(RecallSpanRequest {
            owner: owner(0),
            caller_frame_id: None,
            seq_start: 1,
            seq_end: 2,
            byte_offset: 0,
            keyword_filter: None,
        }),
    )
    .unwrap();
    assert_eq!(recall["span_count"], 0);
    assert!(!recall["page_text"]
        .as_str()
        .unwrap()
        .contains("discarded basil reply"));

    // Retired term postings must not survive into the next ledger epoch,
    // where seq numbers are reused by different content.
    let prefix = term_prefix("conv-ledger", FrameId(0), "tomato").unwrap();
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let (start, end) = record_prefix_range(&transaction, SPAN_TERM_NAMESPACE, &prefix).unwrap();
    assert!(database
        .entity_scan(&mut transaction, &start, &end, 1)
        .unwrap()
        .is_empty());
    drop(transaction);

    let rewritten = vec![user("edited tomato prompt"), assistant("fresh basil reply")];
    execute(&mut database, &append(0, rewritten.clone(), 100_000)).unwrap();
    execute(&mut database, &append(9, rewritten, 100_000)).unwrap();
    let reset_view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let fresh_view = read(&mut database, &compile(9, CompileMode::Normal)).unwrap();
    assert_eq!(
        reset_view["messages"], fresh_view["messages"],
        "a reset frame must compile exactly like a fresh frame over the same transcript"
    );
}

#[test]
fn reset_frame_forgets_archived_episodes_and_rule_board() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    create_conversation(&mut database);
    execute(
        &mut database,
        &append(
            0,
            vec![
                user("first epoch objective"),
                assistant("old archived answer"),
            ],
            100_000,
        ),
    )
    .unwrap();
    let seal = |expected_prev_sealed_seq: u64| {
        LedgerOp::SealEpisode(SealEpisodeRequest {
            owner: owner(0),
            expected_prev_sealed_seq,
            covered_seq_range: (1, 2),
            fallback_deterministic: true,
            episode_payload: None,
            created_at_ms: 2,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        })
    };
    let first = execute_with_identity_scopes(&mut database, &seal(0)).unwrap();
    assert_eq!(first["episode_id"], 1);

    assert_eq!(reset(&mut database, 0).unwrap(), 1);

    execute(
        &mut database,
        &append(
            0,
            vec![
                user("second epoch objective"),
                assistant("new archived answer"),
            ],
            100_000,
        ),
    )
    .unwrap();
    // The episode id restarts at 1, so a surviving compatibility mirror would
    // reject this seal with a conflicting archive payload.
    let second = execute_with_identity_scopes(&mut database, &seal(0)).unwrap();
    assert_eq!(second["episode_id"], 1);
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&view).contains("second epoch objective"));
    assert!(!all_text(&view).contains("first epoch objective"));
}

#[test]
fn reset_frame_keeps_child_frames_and_drops_the_parent_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let entered = execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Enter {
                parent_frame_id: FrameId(0),
                child_frame_id: None,
            },
            created_at_ms: 1,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let child = entered["frame_id"].as_u64().unwrap();
    execute(
        &mut database,
        &append(child, vec![user("child evidence")], 100_000),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Fold {
                child_frame_id: FrameId(child),
                receipt_text: Some("first parent receipt".to_owned()),
            },
            created_at_ms: 2,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let before = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&before).contains("first parent receipt"));

    assert_eq!(reset(&mut database, 0).unwrap(), 0);
    let after = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert_eq!(messages(&after).len(), 1);
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    assert!(!has_subframe_receipt(&database, &mut transaction, &owner(0), FrameId(child)).unwrap());
    drop(transaction);
    // The child frame is an independent transcript: its own view survives.
    let child_view = read(&mut database, &compile(child, CompileMode::Normal)).unwrap();
    assert!(all_text(&child_view).contains("child evidence"));
    // With the receipt index retired, folding the same child again appends a
    // fresh receipt instead of answering the discarded one as a duplicate.
    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Fold {
                child_frame_id: FrameId(child),
                receipt_text: Some("second parent receipt".to_owned()),
            },
            created_at_ms: 3,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let refolded = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&refolded).contains("second parent receipt"));
    assert!(!all_text(&refolded).contains("first parent receipt"));
}

#[test]
fn append_persists_groups_and_compile_returns_four_layers() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    let mut call = assistant("");
    call.tool_calls = vec![ToolCallSpec {
        id: "call-1".to_owned(),
        name: "read_file".to_owned(),
        arguments_json: r#"{"path":"src/lib.rs"}"#.to_owned(),
        arguments_l1_json: String::new(),
    }];
    let first = execute(
        &mut database,
        &append(
            0,
            vec![
                user("hello"),
                call,
                tool_result("read_file", r#"{"path":"src/lib.rs"}"#, "file body", false),
            ],
            100_000,
        ),
    )
    .unwrap();
    assert_eq!(first["seq_start"], 1);
    assert_eq!(first["seq_end"], 3);
    assert_eq!(first["turn_group_id"], 1);

    let second = execute(&mut database, &append(0, vec![user("second")], 100_000)).unwrap();
    assert_eq!(second["seq_start"], 4);
    assert_eq!(second["turn_group_id"], 2);

    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let messages = messages(&view);
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0]["kind"], "system");
    assert_eq!(message_text(&messages[1]), "hello");
    assert_eq!(messages[2]["kind"], "assistant");
    let calls = messages[2]["tool_calls"].as_array().unwrap();
    assert_eq!(calls[0]["arguments_json"], r#"{"path":"src/lib.rs"}"#);
    assert_eq!(messages[3]["kind"], "tool_result");
    assert_eq!(message_text(&messages[4]), "second");
}

#[test]
fn passive_recall_binds_an_older_archived_span_to_a_new_user_message() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &append(
            0,
            vec![user("BlockStore sector alignment is fixed at 4096 bytes")],
            10_000,
        ),
    )
    .unwrap();
    for index in 0..150 {
        execute(
            &mut database,
            &append(
                0,
                vec![user(&format!(
                    "unrelated turn {index} {}",
                    "y".repeat(4000)
                ))],
                20_000,
            ),
        )
        .unwrap();
    }
    let appended = execute(
        &mut database,
        &append(
            0,
            vec![user("what is the sector alignment policy?")],
            20_000,
        ),
    )
    .unwrap();
    assert!(appended["saved_l0_start_group"].as_u64().unwrap() > 1);
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let text = all_text(&view);
    assert!(
        text.contains("recalled_archive_evidence") && text.contains("4096 bytes"),
        "older evidence must ride the new user message: {text}"
    );
}

#[test]
fn the_current_turn_keeps_reasoning_signatures_until_a_new_user_turn() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut thinking = assistant(&"x".repeat(60_000));
    thinking.reasoning_blocks = vec![ReasoningBlock {
        text: Some("private".to_owned()),
        signature: Some("sig-1".to_owned()),
        redacted_data: None,
        provider_hint: Some("anthropic".to_owned()),
    }];
    execute(
        &mut database,
        &append(0, vec![user("do the work"), thinking], 20_000),
    )
    .unwrap();
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let assistant = messages(&view)
        .iter()
        .find(|message| message["kind"] == "assistant")
        .expect("assistant message");
    assert!(
        assistant["content"].as_str().unwrap().contains("L1 Stub"),
        "the single-step valve stubs the oversized assistant"
    );
    let reasoning = assistant["reasoning_blocks"].as_array().unwrap();
    assert_eq!(
        reasoning[0]["signature"], "sig-1",
        "the current turn's signature survives an L1 stub"
    );

    execute(&mut database, &append(0, vec![user("a new turn")], 20_000)).unwrap();
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let assistant = messages(&view)
        .iter()
        .find(|message| message["kind"] == "assistant")
        .expect("old assistant still in L1");
    assert!(
        assistant["reasoning_blocks"].as_array().unwrap().is_empty(),
        "a new human turn ends the keep-alive window"
    );
}

#[test]
fn short_successful_writes_never_get_a_tombstone_and_targets_freeze_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let big = "l".repeat(3000);
    let args = r#"{"path":"server.py"}"#;
    execute(
        &mut database,
        &append(0, vec![tool_result("read_file", args, &big, false)], 2000),
    )
    .unwrap();
    execute(
        &mut database,
        &append(0, vec![tool_result("write_file", args, "ok", false)], 2000),
    )
    .unwrap();
    execute(
        &mut database,
        &append(0, vec![tool_result("read_file", args, &big, false)], 2000),
    )
    .unwrap();
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let meta = load_meta(&database, &mut transaction, &owner(0)).unwrap();
    assert_eq!(meta.pinned_tombstones.get(&1), Some(&3));
    assert_eq!(
        meta.pinned_tombstones.get(&2),
        None,
        "an 8-token 'ok' is cheaper than a 24-token tombstone"
    );
    drop(transaction);

    execute(
        &mut database,
        &append(0, vec![tool_result("read_file", args, &big, false)], 2000),
    )
    .unwrap();
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let meta = load_meta(&database, &mut transaction, &owner(0)).unwrap();
    assert_eq!(
        meta.pinned_tombstones.get(&1),
        Some(&3),
        "a later sweep never rewrites the frozen target"
    );
    assert_eq!(meta.pinned_tombstones.get(&3), Some(&4));
}

#[test]
fn seal_episode_is_cas_fenced_and_fallback_is_deterministic() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &append(0, vec![user("first group"), assistant("done")], 100_000),
    )
    .unwrap();
    let seal = LedgerOp::SealEpisode(SealEpisodeRequest {
        owner: owner(0),
        expected_prev_sealed_seq: 0,
        covered_seq_range: (1, 2),
        fallback_deterministic: true,
        episode_payload: None,
        created_at_ms: 2,
        b_hist_tokens: 100_000,
        policy: POLICY_CODING_REACT,
    });
    let sealed = execute(&mut database, &seal).unwrap();
    assert_eq!(sealed["episode_id"], 1);
    assert_eq!(sealed["sealed_seq"], 2);
    assert_eq!(sealed["projected_sealed_seq"], 0);
    assert_eq!(sealed["origin"], "deterministic_fallback");
    let error = execute(&mut database, &seal).unwrap_err();
    assert_eq!(error.to_string(), "StaleCasRejected");

    // Prefix cache stays intact: Normal still projects the live spans until a
    // high-water sweep or cold-resume settlement adopts `latest_sealed_seq`.
    let normal_before = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(
        !all_text(&normal_before).contains("[Episode #1"),
        "async seal must stage in latest_* without breaking Normal prefix cache"
    );
    let cold_view = read(&mut database, &compile(0, CompileMode::ColdHandoff)).unwrap();
    assert!(all_text(&cold_view).contains("[Episode #1"));

    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::SettleColdResume,
            created_at_ms: 3,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let text = all_text(&view);
    assert!(text.contains("[Episode #1"));
    assert_eq!(
        messages(&view).len(),
        2,
        "only the system prompt and the archive layer remain after settlement"
    );
}

#[test]
fn seal_era_rolls_sixteen_episodes_into_one_logarithmic_block() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for index in 1..=16 {
        execute(
            &mut database,
            &append(
                0,
                vec![user(&format!("group {index}")), assistant("ok")],
                10_000_000,
            ),
        )
        .unwrap();
        let seal = LedgerOp::SealEpisode(SealEpisodeRequest {
            owner: owner(0),
            expected_prev_sealed_seq: (index - 1) * 2,
            covered_seq_range: (index * 2 - 1, index * 2),
            fallback_deterministic: true,
            episode_payload: None,
            created_at_ms: 3,
            b_hist_tokens: 10_000_000,
            policy: POLICY_CODING_REACT,
        });
        execute(&mut database, &seal).unwrap();
    }
    let slice = read(
        &mut database,
        &LedgerOp::LoadSlice(LoadSliceRequest {
            owner: owner(0),
            kind: LoadSliceKind::EraEpisodes {
                episode_start: 1,
                episode_end: 16,
            },
        }),
    )
    .unwrap();
    assert_eq!(slice["episodes"].as_array().unwrap().len(), 16);

    let era = LedgerOp::SealEra(SealEraRequest {
        owner: owner(0),
        expected_prev_era_covered_ep: 0,
        covered_episode_range: (1, 16),
        fallback_deterministic: true,
        era_payload: None,
        created_at_ms: 4,
    });
    let sealed = execute(&mut database, &era).unwrap();
    assert_eq!(sealed["era_id"], 1);
    assert_eq!(sealed["projected_era_id_upto"], 0);
    let normal_before = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(
        !all_text(&normal_before).contains("[Era #1"),
        "async era seal stays staged until sweep or cold-resume"
    );
    let cold_view = read(&mut database, &compile(0, CompileMode::ColdHandoff)).unwrap();
    assert!(all_text(&cold_view).contains("[Era #1"));

    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::SettleColdResume,
            created_at_ms: 5,
            b_hist_tokens: 10_000_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&view).contains("[Era #1"));
}

#[test]
fn rule_board_mutations_stay_invisible_until_a_sweep_or_cold_resume() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(&mut database, &append(0, vec![user("hello")], 100_000)).unwrap();
    let set = LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
        owner: owner(0),
        key: "style".to_owned(),
        value: Some("compact".to_owned()),
        updated_by_seq: 1,
    });
    let first = execute(&mut database, &set).unwrap();
    assert_eq!(first["revision"], 1);
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(!all_text(&view).contains("style = compact"));

    let settle = LedgerOp::FoldFrame(FoldFrameRequest {
        owner: owner(0),
        op: FoldOp::SettleColdResume,
        created_at_ms: 2,
        b_hist_tokens: 100_000,
        policy: POLICY_CODING_REACT,
    });
    execute(&mut database, &settle).unwrap();
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&view).contains("style = compact"));

    let remove = LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
        owner: owner(0),
        key: "style".to_owned(),
        value: None,
        updated_by_seq: 1,
    });
    execute(&mut database, &remove).unwrap();
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(
        all_text(&view).contains("style = compact"),
        "a live mutation never breaks the frozen Layer 3 bytes"
    );
}

#[test]
fn sub_frames_inherit_rules_and_fold_into_one_parent_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
            owner: owner(0),
            key: "tone".to_owned(),
            value: Some("direct".to_owned()),
            updated_by_seq: 0,
        }),
    )
    .unwrap();
    let entered = execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Enter {
                parent_frame_id: FrameId(0),
                child_frame_id: None,
            },
            created_at_ms: 1,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let child = entered["frame_id"].as_u64().unwrap();
    assert_eq!(child, 1);
    execute(
        &mut database,
        &append(child, vec![user("child evidence")], 100_000),
    )
    .unwrap();
    let child_view = read(&mut database, &compile(child, CompileMode::Normal)).unwrap();
    assert!(all_text(&child_view).contains("tone = direct"));

    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Fold {
                child_frame_id: FrameId(child),
                receipt_text: Some("research complete".to_owned()),
            },
            created_at_ms: 2,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let parent_view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&parent_view).contains("[SubFrameReceipt child_frame=1] research complete"));
    let duplicate = read(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Fold {
                child_frame_id: FrameId(child),
                receipt_text: Some("a second fold".to_owned()),
            },
            created_at_ms: 3,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    assert_eq!(duplicate["duplicate"], true);
    let parent_view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert_eq!(
        all_text(&parent_view)
            .matches("[SubFrameReceipt child_frame=1]")
            .count(),
        1
    );

    let recall = LedgerOp::RecallSpan(RecallSpanRequest {
        owner: owner(child),
        caller_frame_id: None,
        seq_start: 1,
        seq_end: 1,
        byte_offset: 0,
        keyword_filter: None,
    });
    let page = read(&mut database, &recall).unwrap();
    assert!(page["page_text"]
        .as_str()
        .unwrap()
        .contains("child evidence"));

    let upward = LedgerOp::RecallSpan(RecallSpanRequest {
        owner: owner(0),
        caller_frame_id: Some(FrameId(child)),
        seq_start: 1,
        seq_end: 1,
        byte_offset: 0,
        keyword_filter: None,
    });
    let error = read(&mut database, &upward).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
fn recall_span_pages_and_keyword_windows_are_bounded() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut lines = Vec::new();
    for index in 0..800 {
        if index == 400 {
            lines.push("ERROR target_sector_mismatch at line 401".to_owned());
        } else {
            lines.push(format!("line {index} padding padding padding"));
        }
    }
    execute(
        &mut database,
        &append(0, vec![user(&lines.join("\n"))], 1_000_000),
    )
    .unwrap();
    let page = read(
        &mut database,
        &LedgerOp::RecallSpan(RecallSpanRequest {
            owner: owner(0),
            caller_frame_id: None,
            seq_start: 1,
            seq_end: 1,
            byte_offset: 0,
            keyword_filter: None,
        }),
    )
    .unwrap();
    let text = page["page_text"].as_str().unwrap();
    assert!(text.len() <= 16_384 + 256);
    assert!(text.contains("byte_offset="));

    let window = read(
        &mut database,
        &LedgerOp::RecallSpan(RecallSpanRequest {
            owner: owner(0),
            caller_frame_id: None,
            seq_start: 1,
            seq_end: 1,
            byte_offset: 0,
            keyword_filter: Some("target_sector_mismatch".to_owned()),
        }),
    )
    .unwrap();
    assert!(window["page_text"]
        .as_str()
        .unwrap()
        .contains("target_sector_mismatch"));
}

#[test]
fn load_slice_returns_complete_group_aligned_spans() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &append(0, vec![user("one"), assistant("two")], 100_000),
    )
    .unwrap();
    execute(
        &mut database,
        &append(0, vec![user("three"), assistant("four")], 100_000),
    )
    .unwrap();
    let slice = read(
        &mut database,
        &LedgerOp::LoadSlice(LoadSliceRequest {
            owner: owner(0),
            kind: LoadSliceKind::EpisodeSpans {
                seq_start: 1,
                seq_end: 10,
            },
        }),
    )
    .unwrap();
    assert_eq!(slice["actual_seq_end"], 4);
    assert_eq!(slice["truncated"], false);
    assert_eq!(slice["items"].as_array().unwrap().len(), 4);
}

#[test]
fn parse_rejects_foreign_owners_and_accepts_alias_fields() {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), json!(OWNER));
    payload.insert("conversation_id".to_owned(), json!("conv-ledger"));
    payload.insert("frame_id".to_owned(), json!(3));
    payload.insert("seq_start".to_owned(), json!(1));
    let parsed = parse("turn.ledger.recall_span", &payload, OWNER)
        .unwrap()
        .expect("recall");
    match parsed {
        LedgerOp::RecallSpan(request) => assert_eq!(request.owner.frame_id, FrameId(3)),
        other => panic!("unexpected op {other:?}"),
    }
    assert!(parse("turn.ledger.recall_span", &payload, OWNER + 1).is_err());
    assert!(parse("turn.get", &payload, OWNER).unwrap().is_none());
}

mod dispatch {
    use super::*;
    use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
    use crate::semantic::{admit_request, AuthenticatedScope};
    use crate::semantic_executor::{execute_admitted_request, SemanticExecutionError};

    fn request(operation: &str, payload: Value, command_id: Option<&str>) -> Request {
        Request {
            correlation_id: [7; 16],
            deadline_unix_ms: 10_000_000_000,
            owner_id: OWNER,
            tenant_id: Some(TENANT),
            command_id: command_id.map(str::to_owned),
            schema_id: crate::generated_storage_operations::STORAGE_SCHEMA_VERSION,
            operation: operation.to_owned(),
            payload: serde_json::to_vec(&payload).unwrap(),
        }
    }

    fn execute(
        database: &mut AuthorityDatabase,
        request: &Request,
    ) -> Result<Value, SemanticExecutionError> {
        let admitted = admit_request(
            request,
            NegotiatedProtocol {
                protocol_version: PROTOCOL_VERSION,
                schema_id: crate::generated_storage_operations::STORAGE_SCHEMA_VERSION,
            },
            AuthenticatedScope {
                owner_id: request.owner_id,
                tenant_id: request.tenant_id,
            },
            1_000,
        )
        .unwrap();
        execute_admitted_request(database, admitted, 1_000)
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn ledger_operations_reach_the_authority_through_semantic_admission() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let append = execute(
            &mut database,
            &request(
                "turn.ledger.append_group",
                json!({
                    "user_id": OWNER,
                    "conversation_id": "conv-ledger",
                    "frame_id": 0,
                    "b_hist_tokens": 100_000,
                    "policy": "coding_react",
                    "created_at_ms": 1,
                    "spans": [{
                        "role": "user",
                        "content_text": "hello from the wire"
                    }]
                }),
                Some("ledger-append-1"),
            ),
        )
        .unwrap();
        assert_eq!(append["seq_start"], 1);
        assert_eq!(append["seq_end"], 1);

        let view = execute(
            &mut database,
            &request(
                "turn.ledger.compile_view",
                json!({
                    "user_id": OWNER,
                    "conversation_id": "conv-ledger",
                    "frame_id": 0,
                    "system_prompt": "SYS"
                }),
                None,
            ),
        )
        .unwrap();
        assert_eq!(view["messages"][1]["content"], "hello from the wire");

        let rule = json!({
            "user_id": OWNER,
            "conversation_id": "conv-ledger",
            "frame_id": 0,
            "op": "set",
            "key": "style",
            "value": "compact"
        });
        let first = execute(
            &mut database,
            &request("turn.rule_board.mutate", rule.clone(), Some("rule-1")),
        )
        .unwrap();
        let replay = execute(
            &mut database,
            &request("turn.rule_board.mutate", rule, Some("rule-1")),
        )
        .unwrap();
        assert_eq!(first, replay, "the command receipt replays exactly");
        assert_eq!(first["revision"], 1);

        let seal = json!({
            "user_id": OWNER,
            "conversation_id": "conv-ledger",
            "frame_id": 0,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 1],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        });
        let sealed = execute(
            &mut database,
            &request("turn.compaction.seal_episode", seal, Some("seal-1")),
        )
        .unwrap();
        assert_eq!(sealed["episode_id"], 1);
        let stale = execute(
            &mut database,
            &request(
                "turn.compaction.seal_episode",
                json!({
                    "user_id": OWNER,
                    "conversation_id": "conv-ledger",
                    "frame_id": 0,
                    "expected_prev_sealed_seq": 0,
                    "covered_seq_range": [1, 1],
                    "fallback_deterministic": true,
                    "b_hist_tokens": 100_000
                }),
                Some("seal-2"),
            ),
        )
        .unwrap_err();
        assert_eq!(stale.code(), "database_conflict");
        match stale {
            SemanticExecutionError::ConflictFence(reason) => {
                assert_eq!(reason, "StaleCasRejected")
            }
            other => panic!("unexpected stale-CAS error: {other:?}"),
        }
    }

    #[test]
    fn seal_episode_and_sync_fallback_mirror_archives_for_active_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        execute(
            &mut database,
            &request(
                "conversation.create",
                json!({
                    "user_id": OWNER,
                    "conv_id": "conv-active-ledger",
                    "title": "Active conversation for ledger archive mirror",
                }),
                Some("conv-create-active-ledger"),
            ),
        )
        .unwrap();

        let append = execute(
            &mut database,
            &request(
                "turn.ledger.append_group",
                json!({
                    "user_id": OWNER,
                    "conversation_id": "conv-active-ledger",
                    "frame_id": 0,
                    "b_hist_tokens": 100_000,
                    "policy": "coding_react",
                    "created_at_ms": 1,
                    "spans": [{
                        "role": "user",
                        "content_text": "hello from active conversation"
                    }]
                }),
                Some("active-ledger-append-1"),
            ),
        )
        .unwrap();
        assert_eq!(append["seq_start"], 1);
        assert_eq!(append["seq_end"], 1);

        let sealed = execute(
            &mut database,
            &request(
                "turn.compaction.seal_episode",
                json!({
                    "user_id": OWNER,
                    "conversation_id": "conv-active-ledger",
                    "frame_id": 0,
                    "expected_prev_sealed_seq": 0,
                    "covered_seq_range": [1, 1],
                    "fallback_deterministic": true,
                    "b_hist_tokens": 100_000
                }),
                Some("active-ledger-seal-1"),
            ),
        )
        .expect("sealing an episode for an active conversation must have identity-claim scope");
        assert_eq!(sealed["episode_id"], 1);

        let archives = execute(
            &mut database,
            &request(
                "compaction_archive.list",
                json!({
                    "user_id": OWNER,
                    "conversation_id": "conv-active-ledger",
                    "limit": 10
                }),
                None,
            ),
        )
        .unwrap();
        assert_eq!(
            archives["archives"].as_array().map(Vec::len),
            Some(1),
            "episode seal must mirror into the compatibility compaction archive"
        );
    }
}

#[test]
fn cold_resume_imports_legacy_working_facts_into_the_rule_board_once() {
    use crate::versioned_document::{self, PutRequest};

    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let digest = {
        let tuple = json!([OWNER, "7", "conv-ledger"]);
        let encoded = serde_json::to_string(&tuple).unwrap();
        let digest = Sha256::digest(encoded.as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    };
    let key = versioned_document::record_key(TENANT, OWNER, "working_facts_v1", &digest).unwrap();
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    versioned_document::put(
        &database,
        &mut transaction,
        PutRequest {
            key,
            namespace: "working_facts_v1".to_owned(),
            logical_key: digest,
            value_json: serde_json::to_vec(&json!({
                "conversationId": "conv-ledger",
                "owner": OWNER,
                "tenant": "7",
                "facts": {
                    "f1": {
                        "text": "Use 4096-byte sectors",
                        "active": true,
                        "status": "observed"
                    },
                    "f2": {
                        "text": "withdrawn fact",
                        "active": false,
                        "status": "withdrawn"
                    }
                }
            }))
            .unwrap(),
            expected_version: None,
            updated_at_ms: 1,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();

    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::SettleColdResume,
            created_at_ms: 2,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let rules = load_rules(&database, &mut transaction, "conv-ledger", FrameId(0)).unwrap();
    assert_eq!(
        rules.entries["wf-f1"].active_value.as_deref(),
        Some("Use 4096-byte sectors")
    );
    assert!(!rules.entries.contains_key("wf-f2"));
    let meta = load_meta(&database, &mut transaction, &owner(0)).unwrap();
    assert_eq!(
        meta.anchored_rules_snapshot
            .get("wf-f1")
            .map(String::as_str),
        Some("Use 4096-byte sectors")
    );
    drop(transaction);

    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    assert!(all_text(&view).contains("wf-f1 = Use 4096-byte sectors"));
}

#[test]
fn conversation_purge_ranges_retire_all_ledger_namespaces() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &append(
            0,
            vec![user("ledger purge alpha"), assistant("ok")],
            100_000,
        ),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
            owner: owner(0),
            key: "rule".to_owned(),
            value: Some("pinned".to_owned()),
            updated_by_seq: 1,
        }),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::SealEpisode(SealEpisodeRequest {
            owner: owner(0),
            expected_prev_sealed_seq: 0,
            covered_seq_range: (1, 2),
            fallback_deterministic: true,
            episode_payload: None,
            created_at_ms: 2,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let entered = execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Enter {
                parent_frame_id: FrameId(0),
                child_frame_id: None,
            },
            created_at_ms: 3,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();
    let child = entered["frame_id"].as_u64().unwrap();
    execute(
        &mut database,
        &LedgerOp::FoldFrame(FoldFrameRequest {
            owner: owner(0),
            op: FoldOp::Fold {
                child_frame_id: FrameId(child),
                receipt_text: Some("done".to_owned()),
            },
            created_at_ms: 4,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();

    // Retire every range returned by conversation_recoverable_ranges.
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let ranges = crate::turn::conversation_recoverable_ranges(&transaction, "conv-ledger").unwrap();
    for (start, end) in ranges {
        let rows = database
            .entity_scan(
                &mut transaction,
                &start,
                &end,
                crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS,
            )
            .unwrap();
        for (key, _) in rows {
            database.entity_delete(&mut transaction, key).unwrap();
        }
    }
    database.commit(transaction).unwrap();

    // Verify zero rows remain in any ledger namespace for this conversation.
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let prefix = conversation_prefix("conv-ledger").unwrap();
    for namespace in CONVERSATION_SCOPED_NAMESPACES {
        let (start, end) = record_prefix_range(&transaction, namespace, &prefix).unwrap();
        let remaining = database
            .entity_scan(&mut transaction, &start, &end, 16)
            .unwrap();
        assert!(
            remaining.is_empty(),
            "ledger namespace {namespace} leaked {} rows after conversation purge",
            remaining.len()
        );
    }
}

#[test]
fn tokenize_preserves_cjk_bigrams_under_heavy_ascii_and_filters_stopwords() {
    let text = "the and for with from alpha01 alpha02 alpha03 alpha04 alpha05 alpha06 \
                alpha07 alpha08 alpha09 alpha10 alpha11 alpha12 alpha13 alpha14 alpha15 \
                alpha16 alpha17 alpha18 alpha19 alpha20 alpha21 alpha22 alpha23 alpha24 \
                数据库压缩优化策略";
    let terms = tokenize(text);
    assert!(!terms.iter().any(|t| t == "the" || t == "and" || t == "for"));
    assert!(
        terms.iter().any(|t| t == "数据" || t == "压缩"),
        "CJK bigrams must not be starved by 24 ASCII identifiers: {terms:?}"
    );
}

#[test]
fn passive_recall_surfaces_recent_match_past_200_older_hits() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    // Write 210 spans sharing the same term "checkpoint", with a unique detail
    // only on the 205th span so ascending scan(200) would have missed it.
    for index in 1..=204 {
        execute(
            &mut database,
            &append(
                0,
                vec![user(&format!(
                    "checkpoint generic filler {index} {}",
                    "z".repeat(1200)
                ))],
                8_000,
            ),
        )
        .unwrap();
    }
    execute(
        &mut database,
        &append(
            0,
            vec![user("checkpoint latest_marker_7788 confirmed")],
            8_000,
        ),
    )
    .unwrap();
    for index in 0..8 {
        execute(
            &mut database,
            &append(
                0,
                vec![user(&format!("recent tail {index} {}", "q".repeat(2500)))],
                8_000,
            ),
        )
        .unwrap();
    }
    let appended = execute(
        &mut database,
        &append(0, vec![user("status of checkpoint")], 8_000),
    )
    .unwrap();
    assert!(appended["saved_l0_start_group"].as_u64().unwrap() > 205);
    let view = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let text = all_text(&view);
    assert!(
        text.contains("latest_marker_7788"),
        "reverse scan must recall recent archived matches past 200 older hits: {text}"
    );
}

#[test]
fn user_multimodal_attachments_survive_l0_and_drop_on_l1() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut msg = user("inspect this diagram");
    msg.images = vec![json!({"url": "data:image/png;base64,AAAA"})];
    msg.videos = vec![json!({"url": "https://example.invalid/clip.mp4"})];
    execute(&mut database, &append(0, vec![msg], 100_000)).unwrap();

    let normal = read(&mut database, &compile(0, CompileMode::Normal)).unwrap();
    let user_msg = &messages(&normal)[1];
    assert_eq!(user_msg["images"].as_array().unwrap().len(), 1);
    assert_eq!(user_msg["videos"].as_array().unwrap().len(), 1);

    let cold = read(&mut database, &compile(0, CompileMode::ColdHandoff)).unwrap();
    let cold_user = &messages(&cold)[1];
    assert!(
        cold_user.get("images").is_none(),
        "L1 degradation drops multimodal attachments"
    );
    assert!(
        cold_user.get("videos").is_none(),
        "L1 degradation drops video attachments"
    );
}

#[test]
fn cold_horizon_reclaims_tool_and_assistant_raw_blobs_and_recall_falls_back_to_l1_preview() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &append(
            0,
            vec![
                user("keep user prompt verbatim"),
                assistant("assistant raw body marker_asst_9911"),
                tool_result(
                    "read_file",
                    r#"{"path":"a.rs"}"#,
                    "tool raw body marker_tool_9922",
                    false,
                ),
            ],
            100_000,
        ),
    )
    .unwrap();

    // Simulate Cold Horizon sliding past seq 3 and invoke reclamation directly.
    let mut transaction = database.begin(TENANT, OWNER).unwrap();
    let mut meta = load_meta(&database, &mut transaction, &owner(0)).unwrap();
    meta.evicted_era_upto = 1;
    meta.evicted_seq_upto = 3;
    let reclaimed =
        reclaim_cold_horizon_span_blobs(&database, &mut transaction, &owner(0), &mut meta).unwrap();
    assert_eq!(
        reclaimed, 2,
        "assistant and tool_result raw blobs reclaimed"
    );
    assert_eq!(meta.reclaimed_blob_seq_upto, 3);
    store_meta(&database, &mut transaction, &owner(0), &meta, 5_000).unwrap();
    database.commit(transaction).unwrap();

    // Verify User raw span survives intact while Assistant/ToolResult raw blobs are gone.
    let mut verify_tx = database.begin(TENANT, OWNER).unwrap();
    assert!(read_span(&database, &mut verify_tx, &owner(0), 1)
        .unwrap()
        .is_some());
    assert!(read_span(&database, &mut verify_tx, &owner(0), 2)
        .unwrap()
        .is_none());
    assert!(read_span(&database, &mut verify_tx, &owner(0), 3)
        .unwrap()
        .is_none());
    drop(verify_tx);

    // `recall_span` over reclaimed range transparently falls back to inline L1 preview.
    let recalled = read(
        &mut database,
        &LedgerOp::RecallSpan(RecallSpanRequest {
            owner: owner(0),
            caller_frame_id: None,
            seq_start: 1,
            seq_end: 3,
            byte_offset: 0,
            keyword_filter: None,
        }),
    )
    .unwrap();
    assert_eq!(reclaimed, 2);
    assert_eq!(recalled["reclaimed_cold_horizon"], true);
    assert_eq!(recalled["span_count"], 3);
    let page = recalled["page_text"].as_str().unwrap();
    assert!(page.contains("keep user prompt verbatim"));
    assert!(page.contains("marker_asst_9911"));
    assert!(page.contains("marker_tool_9922"));
}

#[test]
fn archive_snapshot_returns_incremental_episodes_eras_and_rule_board() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    execute(
        &mut database,
        &append(
            0,
            vec![
                user("Decide storage authority for portable project memory"),
                assistant("We will use .tofu/memory/ Markdown cards as single authority."),
            ],
            100_000,
        ),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::MutateRuleBoard(MutateRuleBoardRequest {
            owner: owner(0),
            key: "storage.authority".to_owned(),
            value: Some("Use .tofu/memory/ as single authority".to_owned()),
            updated_by_seq: 1,
        }),
    )
    .unwrap();
    execute(
        &mut database,
        &LedgerOp::SealEpisode(SealEpisodeRequest {
            owner: owner(0),
            expected_prev_sealed_seq: 0,
            covered_seq_range: (1, 2),
            fallback_deterministic: false,
            episode_payload: Some(json!({
                "schema_version": "tofu.episode-seal/v1",
                "covered_seq_start": 1,
                "covered_seq_end": 2,
                "objective_narrative": "Selected repo-native .tofu/memory/ Markdown authority.",
                "pinned_decisions": ["Store project memory in .tofu/memory/"],
                "rejected_alternatives": ["Host-local SQLite only"],
                "touched_files_and_symbols": ["packages/tofu-memory/src/project_memory/mod.rs"],
                "unresolved_threads": ["Wire Coordinator drawer UI"],
                "anchor_terms": ["project_memory", "tombstone"]
            })),
            created_at_ms: 100,
            b_hist_tokens: 100_000,
            policy: POLICY_CODING_REACT,
        }),
    )
    .unwrap();

    let first = read(
        &mut database,
        &LedgerOp::LoadSlice(LoadSliceRequest {
            owner: owner(0),
            kind: LoadSliceKind::ArchiveSnapshot {
                after_episode_id: 0,
                after_era_id: 0,
            },
        }),
    )
    .unwrap();
    assert_eq!(first["latest_episode_id"], 1);
    assert_eq!(first["latest_era_id"], 0);
    assert_eq!(first["episodes"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["rule_board"]["storage.authority"],
        "Use .tofu/memory/ as single authority"
    );

    // Incremental fetch after episode 1 returns 0 new episodes while preserving latest watermarks & rule_board.
    let second = read(
        &mut database,
        &LedgerOp::LoadSlice(LoadSliceRequest {
            owner: owner(0),
            kind: LoadSliceKind::ArchiveSnapshot {
                after_episode_id: 1,
                after_era_id: 0,
            },
        }),
    )
    .unwrap();
    assert_eq!(second["latest_episode_id"], 1);
    assert!(second["episodes"].as_array().unwrap().is_empty());
    assert_eq!(
        second["rule_board"]["storage.authority"],
        "Use .tofu/memory/ as single authority"
    );
}
