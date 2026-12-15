//! Executable specifications for the unified context ledger. Each test names
//! the invariant it pins; none of them reaches storage or the provider.

use super::context_compiler::{
    compile_view_readonly, select_query_bounds, CompileMode, CompiledContextView, WireMessage,
};
use super::l1_skeleton::{
    build_l1_content_stub, build_passive_recall_attachment, calibrated_token_count,
    compact_tool_arguments_json, compute_dual_span_token_costs, derive_lineage_key,
    extract_error_diagnostics_window, utf8_prefix_by_bytes, utf8_suffix_by_bytes,
};
use super::reconcile_watermarks::{
    compute_history_budget, effective_span_tokens, evict_excess_eras, hard_watermark,
    reconcile_watermarks_on_commit, resolve_span_render_mode, settle_cold_resume_meta,
    ArchiveTokenBreakdown, LoopProjectionPolicy, SpanHeader, SpanRenderMode, SpanRoleKind,
    TurnGroupSummary, POLICY_AUTOPILOT_WORKFLOW, POLICY_CODING_REACT, POLICY_ORDINARY_CHAT,
    POLICY_SUBAGENT_SWARM,
};
use super::span_ledger::{
    render_recall_span_page, ArchiveOrigin, EpisodeBlock, EraBlock, FrameId, FrameMeta, LineageKey,
    ReasoningBlock, RuleBoard, RuleEntry, SeqNo, SpanRecord, SpanRole, ToolCallSpec, TurnGroupId,
};
use serde_json::Value;

const OWNER: u64 = 7;
const SHA: [u8; 32] = [9u8; 32];

fn span(seq: SeqNo, group: u64, role: SpanRole, content: &str, raw: u32, l1: u32) -> SpanRecord {
    SpanRecord {
        owner_user_id: OWNER,
        seq_no: seq,
        frame_id: FrameId(0),
        turn_group_id: TurnGroupId(group),
        role,
        is_meta: false,
        reasoning_blocks: Vec::new(),
        content_text: content.to_owned(),
        content_bytes: None,
        images: Vec::new(),
        videos: Vec::new(),
        l0_recalled_attachment: None,
        content_sha256: SHA,
        tool_calls: Vec::new(),
        lineage_key: LineageKey::None,
        raw_token_cost: raw,
        l1_stub_text: format!("stub-{seq}"),
        l1_token_cost: l1,
        created_at_ms: seq,
    }
}

fn user(seq: SeqNo, group: u64, content: &str, raw: u32, l1: u32) -> SpanRecord {
    span(seq, group, SpanRole::User, content, raw, l1)
}

fn header(seq: SeqNo, role: SpanRoleKind, lineage: LineageKey) -> SpanHeader {
    SpanHeader {
        seq_no: seq,
        role,
        lineage_key: lineage,
        raw_token_cost: 1_000,
        l1_token_cost: 100,
    }
}

fn group(id: u64, spans: Vec<SpanHeader>) -> TurnGroupSummary {
    let first_seq = spans.first().map(|span| span.seq_no).unwrap_or(0);
    let last_seq = spans.last().map(|span| span.seq_no).unwrap_or(0);
    TurnGroupSummary {
        group_id: TurnGroupId(id),
        first_seq,
        last_seq,
        spans,
    }
}

fn compile(
    meta: &FrameMeta,
    rules: &RuleBoard,
    eras: &[EraBlock],
    episodes: &[EpisodeBlock],
    spans: &[SpanRecord],
) -> CompiledContextView {
    compile_view_readonly(
        "SYS",
        CompileMode::Normal,
        meta,
        rules,
        eras,
        episodes,
        spans,
    )
}

fn file_lineage(path: &str) -> LineageKey {
    LineageKey::FileFullRead {
        normalized_path: path.to_owned(),
    }
}

#[test]
fn utf8_truncation_never_splits_a_scalar() {
    let cjk = "你好世界";
    assert_eq!(utf8_prefix_by_bytes(cjk, 4), "你");
    assert_eq!(utf8_suffix_by_bytes(cjk, 4), "界");

    let greek = "αβγδ";
    assert_eq!(utf8_prefix_by_bytes(greek, 3), "α");
    assert_eq!(utf8_suffix_by_bytes(greek, 5), "γδ");

    assert_eq!(utf8_prefix_by_bytes("abc", 10), "abc");
    assert_eq!(utf8_suffix_by_bytes("abc", 10), "abc");
}

#[test]
fn calibrated_token_count_matches_the_engine_rule() {
    assert_eq!(calibrated_token_count(""), 0);
    assert_eq!(calibrated_token_count("abcd"), 1);
    assert_eq!(calibrated_token_count("abcde"), 2);
    assert_eq!(calibrated_token_count("你好"), 3);
    assert_eq!(calibrated_token_count("a你"), 3);
}

#[test]
fn compact_tool_arguments_preserves_location_keys_and_valid_json() {
    let raw = serde_json::json!({
        "command": "cargo test --locked --offline ".repeat(80),
        "path": "/tmp/kept.rs",
        "items": (0..100).collect::<Vec<u64>>(),
        "blob": "x".repeat(4_000),
    })
    .to_string();
    assert!(raw.len() > 1024);

    let compacted = compact_tool_arguments_json(&raw, 42);
    let parsed: Value = serde_json::from_str(&compacted).expect("L1 arguments stay legal JSON");
    assert_eq!(parsed["path"], "/tmp/kept.rs");
    let serialized = serde_json::to_string(&parsed).expect("re-encode");
    assert!(
        serialized.contains("recall_span(seq_start=42"),
        "the compacted document carries pagination provenance: {serialized}"
    );
    assert!(
        compacted.len() < raw.len(),
        "compaction must reduce the argument document"
    );
}

#[test]
fn compact_tool_arguments_leaves_small_documents_untouched() {
    let raw = r#"{"path":"/tmp/a.rs","command":"ls"}"#;
    assert_eq!(compact_tool_arguments_json(raw, 3), raw);
}

#[test]
fn diagnostics_keep_error_lines_and_the_traceback_conclusion() {
    let content = "start\n\
        Traceback (most recent call last):\n\
        \x20 File \"a.py\", line 1, in <module>\n\
        \x20   main()\n\
        \x20 File \"b.py\", line 2, in main\n\
        \x20   raise ValueError(\"boom\")\n\
        ValueError: boom\n";
    let diag = extract_error_diagnostics_window(content, 1024);
    assert!(diag.contains("Traceback (most recent call last):"));
    assert!(diag.contains("ValueError: boom"));
}

#[test]
fn tool_result_stub_keeps_head_tail_status_and_diagnostics() {
    let content = format!(
        "{}\nError: kaboom\n{}",
        "ok line\n".repeat(120),
        "tail line\n".repeat(120)
    );
    let stub = build_l1_content_stub(
        7,
        &SpanRole::ToolResult {
            tool_call_id: "call-7".to_owned(),
            tool_name: "run_command".to_owned(),
            is_error: true,
        },
        &content,
        &SHA,
    );
    assert!(stub.contains("[ToolReceipt seq=7"));
    assert!(stub.contains("status=err"));
    assert!(stub.contains("--- DIAGNOSTICS ---"));
    assert!(stub.contains("kaboom"));
    assert!(stub.contains("[EndReceipt"));
    assert!(stub.contains("sha256="));
}

#[test]
fn user_stub_keeps_head_and_tail_and_reports_the_omission() {
    let content = format!("{}{}", "head ".repeat(300), " tail".repeat(300));
    let stub = build_l1_content_stub(8, &SpanRole::User, &content, &SHA);
    assert!(stub.contains("[L1 Stub"));
    assert!(stub.contains("seq=8"));
    assert!(stub.contains("recall_span"));
    assert!(stub.len() < content.len());
}

#[test]
fn passive_attachment_is_verbatim_in_l0_and_stripped_in_l1() {
    let candidate = user(3, 1, "archived evidence", 10, 5);
    let attachment = build_passive_recall_attachment(&[candidate], 4096)
        .expect("non-empty candidates produce an attachment");
    assert!(attachment.contains("<recalled_archive_evidence"));
    assert!(attachment.contains("[seq=3]"));

    let mut bound = user(9, 1, "fresh question", 10, 5);
    bound.l0_recalled_attachment = Some(attachment.clone());

    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(1);
    let l0 = compile(&meta, &RuleBoard::default(), &[], &[], &[bound.clone()]);
    match &l0.messages[1] {
        WireMessage::User { content, .. } => assert!(content.contains("archived evidence")),
        other => panic!("expected user message, got {other:?}"),
    }

    meta.saved_l0_start_group = TurnGroupId(2);
    let l1 = compile(&meta, &RuleBoard::default(), &[], &[], &[bound]);
    match &l1.messages[1] {
        WireMessage::User { content, .. } => {
            assert_eq!(content, "stub-9");
            assert!(!content.contains("archived evidence"));
        }
        other => panic!("expected user message, got {other:?}"),
    }
}

#[test]
fn compiler_orders_four_layers_and_caps_breakpoints() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(2);
    meta.anchored_rule_revision = 1;
    meta.anchored_rules_snapshot
        .insert("old_rule".to_owned(), "kept".to_owned());
    meta.evicted_era_upto = 1;
    meta.evicted_seq_upto = 50;

    let mut rules = RuleBoard {
        revision: 2,
        ..RuleBoard::default()
    };
    rules.entries.insert(
        "old_rule".to_owned(),
        RuleEntry {
            key: "old_rule".to_owned(),
            active_value: Some("kept".to_owned()),
            updated_at_revision: 1,
            updated_by_seq: 10,
        },
    );
    rules.entries.insert(
        "new_rule".to_owned(),
        RuleEntry {
            key: "new_rule".to_owned(),
            active_value: Some("deferred".to_owned()),
            updated_at_revision: 2,
            updated_by_seq: 11,
        },
    );

    let era = EraBlock {
        era_id: 1,
        frame_id: FrameId(0),
        covered_episode_range: (1, 16),
        covered_seq_range: (1, 40),
        macro_summary: "era summary".to_owned(),
        global_milestones: Vec::new(),
        anchor_terms: Vec::new(),
        token_cost: 50,
        origin: ArchiveOrigin::DeterministicFallback,
    };
    let episode = EpisodeBlock {
        episode_id: 17,
        frame_id: FrameId(0),
        covered_seq_range: (41, 48),
        objective_narrative: "episode summary".to_owned(),
        pinned_decisions: vec!["keep the API".to_owned()],
        rejected_alternatives: Vec::new(),
        touched_files_and_symbols: Vec::new(),
        unresolved_threads: vec!["open thread".to_owned()],
        anchor_terms: Vec::new(),
        token_cost: 30,
        origin: ArchiveOrigin::AsyncModelSummary,
    };

    let first_user = user(1, 1, "earlier turn", 5, 5);
    let mut assistant = span(2, 1, SpanRole::Assistant, "assistant body", 200, 20);
    assistant.reasoning_blocks = vec![ReasoningBlock {
        text: Some("private thought".to_owned()),
        signature: Some("sig-1".to_owned()),
        redacted_data: None,
        provider_hint: None,
    }];
    assistant.tool_calls = vec![ToolCallSpec {
        id: "call-1".to_owned(),
        name: "read_file".to_owned(),
        arguments_json: r#"{"path":"/tmp/a.rs"}"#.to_owned(),
        arguments_l1_json: r#"{"path":"/tmp/a.rs","_stub":true}"#.to_owned(),
    }];
    let tool = span(
        3,
        1,
        SpanRole::ToolResult {
            tool_call_id: "call-1".to_owned(),
            tool_name: "read_file".to_owned(),
            is_error: false,
        },
        "tool body",
        100,
        10,
    );
    let live = user(4, 2, "live body", 10, 10);

    let view = compile(
        &meta,
        &rules,
        &[era],
        &[episode],
        &[first_user, assistant, tool, live],
    );

    assert!(matches!(view.messages[0], WireMessage::System { .. }));
    match &view.messages[1] {
        WireMessage::User {
            content,
            is_meta,
            cache_breakpoint,
            ..
        } => {
            assert!(*is_meta);
            assert!(*cache_breakpoint);
            assert!(content.contains("<archived_conversation_ledger>"));
            assert!(content.contains("[ColdArchive eras=1..=1"));
            assert!(content.contains("[Era #1"));
            assert!(content.contains("[Episode #17"));
        }
        other => panic!("expected archive user message, got {other:?}"),
    }
    match &view.messages[2] {
        WireMessage::User {
            content, is_meta, ..
        } => {
            assert!(*is_meta);
            assert!(content.contains("old_rule = kept"));
            assert!(!content.contains("new_rule"));
        }
        other => panic!("expected rule board user message, got {other:?}"),
    }
    match &view.messages[4] {
        WireMessage::Assistant {
            reasoning_blocks,
            content,
            tool_calls,
            cache_breakpoint,
        } => {
            assert!(
                reasoning_blocks.is_empty(),
                "L1 drops a previous turn's reasoning"
            );
            assert_eq!(content, "stub-2");
            assert_eq!(
                tool_calls[0].arguments_json,
                r#"{"path":"/tmp/a.rs","_stub":true}"#
            );
            assert!(!cache_breakpoint);
        }
        other => panic!("expected assistant message, got {other:?}"),
    }
    match &view.messages[5] {
        WireMessage::ToolResult {
            cache_breakpoint, ..
        } => assert!(*cache_breakpoint, "L1 end carries breakpoint 3"),
        other => panic!("expected tool result, got {other:?}"),
    }
    match &view.messages[6] {
        WireMessage::User {
            content,
            cache_breakpoint,
            ..
        } => {
            assert_eq!(content, "live body");
            assert!(*cache_breakpoint, "the committed end carries breakpoint 4");
        }
        other => panic!("expected live user message, got {other:?}"),
    }
    assert_eq!(view.cache_breakpoint_count(), 4);
}

#[test]
fn compiler_keeps_l0_reasoning_and_full_arguments() {
    let meta = FrameMeta::new(FrameId(0), None);
    let mut assistant = span(1, 1, SpanRole::Assistant, "body", 50, 10);
    assistant.reasoning_blocks = vec![ReasoningBlock {
        text: Some("thought".to_owned()),
        signature: Some("sig".to_owned()),
        redacted_data: None,
        provider_hint: None,
    }];
    assistant.tool_calls = vec![ToolCallSpec {
        id: "call".to_owned(),
        name: "read_file".to_owned(),
        arguments_json: r#"{"path":"/tmp/a.rs","full":true}"#.to_owned(),
        arguments_l1_json: r#"{"path":"/tmp/a.rs"}"#.to_owned(),
    }];

    let view = compile(&meta, &RuleBoard::default(), &[], &[], &[assistant]);
    match &view.messages[1] {
        WireMessage::Assistant {
            reasoning_blocks,
            tool_calls,
            ..
        } => {
            assert_eq!(reasoning_blocks.len(), 1);
            assert_eq!(reasoning_blocks[0].signature.as_deref(), Some("sig"));
            assert_eq!(
                tool_calls[0].arguments_json,
                r#"{"path":"/tmp/a.rs","full":true}"#
            );
        }
        other => panic!("expected assistant message, got {other:?}"),
    }
    assert_eq!(view.cache_breakpoint_count(), 2);
}

#[test]
fn compiler_omits_the_archive_layer_when_nothing_is_archived() {
    let meta = FrameMeta::new(FrameId(0), None);
    let view = compile(
        &meta,
        &RuleBoard::default(),
        &[],
        &[],
        &[user(1, 1, "hello", 5, 5)],
    );
    assert_eq!(view.messages.len(), 2);
    assert!(matches!(view.messages[0], WireMessage::System { .. }));
    assert_eq!(view.cache_breakpoint_count(), 2);
}

#[test]
fn tombstone_targets_are_frozen_once() {
    let path = "/src/lib.rs";
    let policy = LoopProjectionPolicy {
        archive_budget_ratio: 0.2,
        l1_budget_ratio: 0.2,
        l0_high_watermark_ratio: 0.2,
        l0_low_watermark_ratio: 0.1,
        soft_seal_trigger_ratio: 0.65,
        passive_recall_max_bytes: 0,
        enable_passive_recall: false,
        aggressive_file_tombstone: true,
    };
    let group_for = |seq: SeqNo, id: u64| {
        group(
            id,
            vec![header(seq, SpanRoleKind::ToolResult, file_lineage(path))],
        )
    };
    let mut meta = FrameMeta::new(FrameId(0), None);
    let first = vec![group_for(1, 1), group_for(2, 2), group_for(3, 3)];
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &first,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        10_000,
        &policy,
    );
    assert_eq!(meta.saved_l0_start_group, TurnGroupId(3));
    assert_eq!(meta.pinned_tombstones.get(&1), Some(&3));
    assert_eq!(meta.pinned_tombstones.get(&2), Some(&3));

    let mut extended = first.clone();
    extended.push(group_for(4, 4));
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &extended,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        8_000,
        &policy,
    );
    assert_eq!(meta.pinned_tombstones.get(&1), Some(&3));
    assert_eq!(meta.pinned_tombstones.get(&2), Some(&3));
    assert_eq!(meta.pinned_tombstones.get(&3), Some(&4));

    let mut extended = extended.clone();
    extended.push(group_for(5, 5));
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &extended,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        8_000,
        &policy,
    );
    assert_eq!(
        meta.pinned_tombstones.get(&3),
        Some(&4),
        "an existing tombstone target must never be rewritten"
    );
    assert_eq!(meta.pinned_tombstones.get(&4), Some(&5));
}

#[test]
fn a_single_oversized_group_degrades_the_largest_spans_first() {
    let spans = vec![
        SpanHeader {
            seq_no: 1,
            role: SpanRoleKind::ToolResult,
            lineage_key: LineageKey::None,
            raw_token_cost: 400,
            l1_token_cost: 100,
        },
        SpanHeader {
            seq_no: 2,
            role: SpanRoleKind::ToolResult,
            lineage_key: LineageKey::None,
            raw_token_cost: 300,
            l1_token_cost: 50,
        },
        SpanHeader {
            seq_no: 3,
            role: SpanRoleKind::ToolResult,
            lineage_key: LineageKey::None,
            raw_token_cost: 100,
            l1_token_cost: 100,
        },
    ];
    let groups = vec![group(1, spans)];
    let policy = LoopProjectionPolicy {
        archive_budget_ratio: 0.2,
        l1_budget_ratio: 0.2,
        l0_high_watermark_ratio: 0.2,
        l0_low_watermark_ratio: 0.1,
        soft_seal_trigger_ratio: 0.65,
        passive_recall_max_bytes: 0,
        enable_passive_recall: false,
        aggressive_file_tombstone: true,
    };
    let mut meta = FrameMeta::new(FrameId(0), None);
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        1_000,
        &policy,
    );

    assert!(meta.forced_stub_seqs.contains(&1));
    assert!(meta.forced_stub_seqs.contains(&2));
    assert!(!meta.forced_stub_seqs.contains(&3));
    assert_eq!(
        meta.saved_l0_start_group,
        TurnGroupId(1),
        "the latest group is never severed from the L0 tail"
    );
}

#[test]
fn soft_seal_ticket_covers_every_unsealed_l1_group() {
    let groups: Vec<TurnGroupSummary> = (1..=12)
        .map(|id| {
            group(
                id,
                vec![header(id, SpanRoleKind::Assistant, LineageKey::None)],
            )
        })
        .collect();
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(20);
    let policy = POLICY_ORDINARY_CHAT;
    let outcome = reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        100_000,
        &policy,
    );
    let ticket = outcome
        .soft_seal_ticket
        .expect("12 unsealed groups trigger");
    assert_eq!(ticket.expected_prev_sealed_seq, 0);
    assert_eq!(ticket.seal_seq_range, (1, 12));
}

#[test]
fn soft_seal_skips_tiny_unsealed_l1_below_episode_size() {
    let groups: Vec<TurnGroupSummary> = (1..=12)
        .map(|id| {
            let mut h = header(id, SpanRoleKind::Assistant, LineageKey::None);
            h.l1_token_cost = 10;
            group(id, vec![h])
        })
        .collect();
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(20);
    let outcome = reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        100_000,
        &POLICY_ORDINARY_CHAT,
    );
    assert!(
        outcome.soft_seal_ticket.is_none(),
        "120 tokens of L1 stubs must not fire an LLM seal that expands into a ~400-token episode"
    );
}

#[test]
fn era_ticket_requires_sixteen_covered_episodes() {
    let groups = vec![group(
        1,
        vec![header(1, SpanRoleKind::User, LineageKey::None)],
    )];
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.latest_episode_id = 16;
    let outcome = reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        100_000,
        &POLICY_ORDINARY_CHAT,
    );
    let ticket = outcome
        .era_rollup_ticket
        .expect("16 episodes trigger an era rollup");
    assert_eq!(ticket.expected_prev_era_covered_ep, 0);
    assert_eq!(ticket.episode_range, (1, 16));
}

#[test]
fn cold_handoff_degrades_everything_out_of_l0_and_reads_latest_bounds() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.latest_sealed_seq = 9;
    meta.projected_sealed_seq = 4;
    meta.latest_era_covered_ep = 3;
    meta.projected_era_covered_ep = 1;
    meta.latest_era_id = 2;
    meta.projected_era_id_upto = 1;
    let bounds = select_query_bounds(&meta, CompileMode::ColdHandoff);
    assert_eq!(bounds.episode_id_gt, 3);
    assert_eq!(bounds.episode_end_seq_lte, 9);
    assert_eq!(bounds.active_span_seq_gt, 9);
    let normal = select_query_bounds(&meta, CompileMode::Normal);
    assert_eq!(normal.episode_id_gt, 1);
    assert_eq!(normal.active_span_seq_gt, 4);

    let assistant = span(10, 1, SpanRole::Assistant, "live body", 100, 10);
    let view = compile_view_readonly(
        "SYS",
        CompileMode::ColdHandoff,
        &meta,
        &RuleBoard::default(),
        &[],
        &[],
        &[assistant],
    );
    match &view.messages[1] {
        WireMessage::Assistant { content, .. } => {
            assert_eq!(content, "stub-10", "cold handoff degrades every live span");
        }
        other => panic!("expected assistant message, got {other:?}"),
    }
}

#[test]
fn shipped_policies_validate_and_charge_the_expected_partitions() {
    for policy in [
        POLICY_ORDINARY_CHAT,
        POLICY_CODING_REACT,
        POLICY_AUTOPILOT_WORKFLOW,
        POLICY_SUBAGENT_SWARM,
    ] {
        policy.validate().expect("preset is a legal budget split");
        assert!(
            policy.archive_budget_ratio + policy.l1_budget_ratio + policy.l0_high_watermark_ratio
                <= 1.0001
        );
    }
    assert_eq!(POLICY_ORDINARY_CHAT.passive_recall_max_bytes, 8192);
    let swarm = POLICY_SUBAGENT_SWARM;
    assert!(!swarm.enable_passive_recall);
    assert!(POLICY_ORDINARY_CHAT.validate().is_ok());
}

#[test]
fn history_budget_reserves_overhead_and_never_drops_below_the_floor() {
    assert_eq!(
        compute_history_budget(200_000, 10_000, 8_000, 1_200),
        200_000 - 10_000 - 8_000 - 1_200 - 4_000
    );
    assert_eq!(compute_history_budget(8_000, 7_000, 0, 1_200), 4_096);
    assert_eq!(hard_watermark(10_000), 8_500);
}

#[test]
fn render_mode_precedence_is_micro_then_tombstone_then_l1() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(2);
    meta.forced_stub_seqs.insert(3);
    meta.forced_micro_stub_seqs.insert(3);
    meta.pinned_tombstones.insert(4, 9);

    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(2), 3),
        SpanRenderMode::MicroReceipt
    );
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(2), 4),
        SpanRenderMode::Tombstone { newer_seq: 9 }
    );
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(1), 5),
        SpanRenderMode::L1Stub
    );
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(2), 5),
        SpanRenderMode::L0Verbatim
    );

    let header = SpanHeader {
        seq_no: 3,
        role: SpanRoleKind::ToolResult,
        lineage_key: LineageKey::None,
        raw_token_cost: 900,
        l1_token_cost: 90,
    };
    assert_eq!(effective_span_tokens(&meta, TurnGroupId(2), &header), 20);
}

#[test]
fn rule_board_revision_moves_only_on_a_real_change() {
    let mut board = RuleBoard::default();
    assert!(board.mutate("build.command", Some("make test".to_owned()), 1));
    assert_eq!(board.revision, 1);
    assert!(!board.mutate("build.command", Some("make test".to_owned()), 2));
    assert_eq!(board.revision, 1);
    assert!(board.mutate("build.command", None, 3));
    assert_eq!(board.revision, 2);
    assert!(board.entries.is_empty());
    assert!(!board.mutate("build.command", None, 4));
    assert_eq!(board.revision, 2);
}

#[test]
fn span_record_round_trip_preserves_reasoning_signatures() {
    let mut record = span(1, 1, SpanRole::Assistant, "body", 10, 5);
    record.reasoning_blocks = vec![
        ReasoningBlock {
            text: Some("thought".to_owned()),
            signature: Some("anthropic-signature".to_owned()),
            redacted_data: None,
            provider_hint: Some("anthropic".to_owned()),
        },
        ReasoningBlock {
            text: None,
            signature: None,
            redacted_data: Some("redacted".to_owned()),
            provider_hint: Some("anthropic".to_owned()),
        },
    ];
    let encoded = serde_json::to_string(&record).expect("serialize");
    let decoded: SpanRecord = serde_json::from_str(&encoded).expect("deserialize");
    assert_eq!(decoded, record);
}

fn content_signature(messages: &[WireMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|message| match message {
            WireMessage::System { content, .. } => format!("S:{content}"),
            WireMessage::User {
                content, is_meta, ..
            } => format!("U:{is_meta}:{content}"),
            WireMessage::Assistant {
                content,
                reasoning_blocks,
                tool_calls,
                ..
            } => format!("A:{content}:{reasoning_blocks:?}:{tool_calls:?}"),
            WireMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                ..
            } => format!("T:{tool_call_id}:{tool_name}:{is_error}:{content}"),
        })
        .collect()
}

#[test]
fn utf8_paging_never_panics_at_any_byte_threshold() {
    let text = format!(
        "{}{}{}{}",
        "中文测试".repeat(64),
        "日本語".repeat(64),
        "🙂🚀".repeat(64),
        "ascii".repeat(64)
    );
    for limit in 0..=4096 {
        let prefix = utf8_prefix_by_bytes(&text, limit);
        let suffix = utf8_suffix_by_bytes(&text, limit);
        assert!(prefix.len() <= limit.min(text.len()));
        assert!(suffix.len() <= limit.min(text.len()));
        assert!(prefix.is_char_boundary(prefix.len()));
        assert!(suffix.is_char_boundary(0));
    }

    let span = user(1, 1, &text, 10, 10);
    for offset in 0..=text.len() + 8 {
        let page = render_recall_span_page(std::slice::from_ref(&span), offset, None);
        assert!(!page.is_empty());
    }
    let keyword_page = render_recall_span_page(&[span], 0, Some("ASCII"));
    assert!(keyword_page.contains("L1:") || keyword_page.contains("No lines matched"));
}

#[test]
fn thirty_two_kib_tool_arguments_shrink_by_an_order_of_magnitude() {
    let raw = serde_json::json!({
        "file_path": "/mnt/data/generated.txt",
        "content": "x".repeat(32 * 1024),
        "mode": "write",
    })
    .to_string();
    let compacted = compact_tool_arguments_json(&raw, 77);
    let parsed: Value = serde_json::from_str(&compacted).expect("legal JSON");
    assert_eq!(parsed["file_path"], "/mnt/data/generated.txt");
    assert!(compacted.len() < raw.len() / 10);

    let call = ToolCallSpec {
        id: "call-32k".to_owned(),
        name: "write_file".to_owned(),
        arguments_json: raw.clone(),
        arguments_l1_json: compacted.clone(),
    };
    let (raw_tokens, l1_tokens) = compute_dual_span_token_costs(
        "tool body",
        None,
        "tool body",
        &[],
        &[call],
        calibrated_token_count,
    );
    assert!(raw_tokens > 1_000);
    assert!(
        (l1_tokens as f64) < 0.1 * (raw_tokens as f64),
        "raw={raw_tokens} l1={l1_tokens}"
    );
}

#[test]
fn diagnostics_capture_rust_error_location_and_python_traceback_tail() {
    let mut lines = vec!["noise".to_owned(); 5_000];
    lines[2_299] = "error[E0308]: mismatched types".to_owned();
    lines[2_300] = " --> src/lib.rs:84:9".to_owned();
    lines[4_997] = "Traceback (most recent call last):".to_owned();
    lines[4_998] = "  File \"a.py\", line 1, in <module>".to_owned();
    lines[4_999] = "ValueError: boom".to_owned();
    let diagnostics = extract_error_diagnostics_window(&lines.join("\n"), 1_024);
    assert!(diagnostics.contains("E0308"));
    assert!(diagnostics.contains("src/lib.rs:84:9"));
    assert!(diagnostics.contains("ValueError: boom"));
    assert!(diagnostics.len() <= 1_024);
}

#[test]
fn tombstones_freeze_at_the_sweep_and_survive_a_third_read() {
    let path = "server.py";
    let first_groups = vec![
        group(
            1,
            vec![header(5, SpanRoleKind::ToolResult, file_lineage(path))],
        ),
        group(
            2,
            vec![header(10, SpanRoleKind::ToolResult, file_lineage(path))],
        ),
    ];
    let policy = LoopProjectionPolicy {
        archive_budget_ratio: 0.2,
        l1_budget_ratio: 0.2,
        l0_high_watermark_ratio: 0.2,
        l0_low_watermark_ratio: 0.1,
        soft_seal_trigger_ratio: 0.65,
        passive_recall_max_bytes: 0,
        enable_passive_recall: false,
        aggressive_file_tombstone: true,
    };
    let mut meta = FrameMeta::new(FrameId(0), None);

    // Below the high watermark the sweep has not run: no tombstone is created.
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &first_groups[..1],
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        10_000,
        &policy,
    );
    assert!(meta.pinned_tombstones.is_empty());

    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &first_groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        900,
        &policy,
    );
    assert_eq!(meta.pinned_tombstones.get(&5), Some(&10));

    let mut with_third_read = first_groups.clone();
    with_third_read.push(group(
        3,
        vec![header(25, SpanRoleKind::ToolResult, file_lineage(path))],
    ));
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &with_third_read,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        900,
        &policy,
    );
    assert_eq!(
        meta.pinned_tombstones.get(&5),
        Some(&10),
        "the first tombstone target must never be rewritten"
    );
    assert_eq!(meta.pinned_tombstones.get(&10), Some(&25));
}

#[test]
fn appending_in_l0_never_changes_prior_message_bytes() {
    let meta = FrameMeta::new(FrameId(0), None);
    let mut spans = Vec::new();
    let mut previous: Vec<String> = Vec::new();
    for seq in 1..=10 {
        spans.push(user(seq, seq, &format!("body-{seq}"), 10, 10));
        let view = compile(&meta, &RuleBoard::default(), &[], &[], &spans);
        let signature = content_signature(&view.messages);
        if seq > 1 {
            assert_eq!(
                &signature[..previous.len()],
                &previous[..],
                "prefix drifted at seq {seq}"
            );
        }
        previous = signature;
    }
}

#[test]
fn a_group_at_one_and_a_half_times_the_budget_keeps_pairing_and_fits() {
    let mut assistant = span(1, 1, SpanRole::Assistant, "assistant", 8_000, 10);
    assistant.tool_calls = vec![ToolCallSpec {
        id: "call-big".to_owned(),
        name: "write_file".to_owned(),
        arguments_json: r#"{"file_path":"/tmp/big"}"#.to_owned(),
        arguments_l1_json: r#"{"file_path":"/tmp/big"}"#.to_owned(),
    }];
    let tool = span(
        3,
        1,
        SpanRole::ToolResult {
            tool_call_id: "call-big".to_owned(),
            tool_name: "write_file".to_owned(),
            is_error: false,
        },
        "tool output",
        8_000,
        10,
    );
    let groups = vec![group(
        1,
        vec![
            SpanHeader {
                seq_no: 1,
                role: SpanRoleKind::Assistant,
                lineage_key: LineageKey::None,
                raw_token_cost: 8_000,
                l1_token_cost: 10,
            },
            SpanHeader {
                seq_no: 2,
                role: SpanRoleKind::ToolResult,
                lineage_key: LineageKey::None,
                raw_token_cost: 8_000,
                l1_token_cost: 10,
            },
        ],
    )];
    let policy = LoopProjectionPolicy {
        archive_budget_ratio: 0.2,
        l1_budget_ratio: 0.2,
        l0_high_watermark_ratio: 0.5,
        l0_low_watermark_ratio: 0.1,
        soft_seal_trigger_ratio: 0.65,
        passive_recall_max_bytes: 0,
        enable_passive_recall: false,
        aggressive_file_tombstone: true,
    };
    let mut meta = FrameMeta::new(FrameId(0), None);
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        10_000,
        &policy,
    );
    assert!(meta.forced_stub_seqs.contains(&1));
    assert!(meta.forced_stub_seqs.contains(&2));
    let effective: u32 = groups[0]
        .spans
        .iter()
        .map(|span| effective_span_tokens(&meta, TurnGroupId(1), span))
        .sum();
    assert!(effective <= 10_000);

    let view = compile(&meta, &RuleBoard::default(), &[], &[], &[assistant, tool]);
    let assistant_call = view.messages.iter().find_map(|message| match message {
        WireMessage::Assistant { tool_calls, .. } => tool_calls.first(),
        _ => None,
    });
    assert_eq!(
        assistant_call.expect("assistant call survives").id,
        "call-big"
    );
    let tool_result = view.messages.iter().find_map(|message| match message {
        WireMessage::ToolResult { tool_call_id, .. } => Some(tool_call_id),
        _ => None,
    });
    assert_eq!(tool_result.expect("tool result survives"), "call-big");
}

#[test]
fn forty_one_eras_evict_the_oldest_ten_and_render_a_cold_marker() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.latest_era_id = 41;
    meta.projected_era_id_upto = 41;
    meta.latest_era_covered_ep = 41 * 16;
    meta.projected_era_covered_ep = 41 * 16;
    let groups = vec![group(
        1,
        vec![SpanHeader {
            seq_no: 1,
            role: SpanRoleKind::User,
            lineage_key: LineageKey::None,
            raw_token_cost: 600,
            l1_token_cost: 600,
        }],
    )];
    let policy = LoopProjectionPolicy {
        archive_budget_ratio: 0.2,
        l1_budget_ratio: 0.2,
        l0_high_watermark_ratio: 0.5,
        l0_low_watermark_ratio: 0.1,
        soft_seal_trigger_ratio: 0.65,
        passive_recall_max_bytes: 0,
        enable_passive_recall: false,
        aggressive_file_tombstone: true,
    };
    reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown {
            era_tokens: 100,
            episode_tokens: 0,
        },
        |era| Some(era * 100),
        1_000,
        &policy,
    );
    assert_eq!(meta.evicted_era_upto, 10);
    assert_eq!(meta.evicted_seq_upto, 1_000);

    let view = compile(&meta, &RuleBoard::default(), &[], &[], &[]);
    match &view.messages[1] {
        WireMessage::User { content, .. } => {
            assert!(content.contains("[ColdArchive eras=1..=10"));
        }
        other => panic!("expected cold archive message, got {other:?}"),
    }
}

#[test]
fn lineage_ignores_partial_reads_errors_and_non_resource_calls() {
    assert_eq!(
        derive_lineage_key("read_file", r#"{"path":"./src/lib.rs"}"#, false),
        file_lineage("src/lib.rs")
    );
    assert_eq!(
        derive_lineage_key(
            "read_file",
            r#"{"path":"src/lib.rs","offset":10,"limit":50}"#,
            false
        ),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key("read_file", r#"{"path":"src/lib.rs"}"#, true),
        LineageKey::None,
        "an errored read never supersedes the healthy one"
    );
    assert_eq!(
        derive_lineage_key("write_file", r#"{"file_path":"a.rs"}"#, false),
        file_lineage("a.rs")
    );
    assert_eq!(
        derive_lineage_key("subagent_status", r#"{"agent_id":"agent-7"}"#, false),
        LineageKey::StatusPoll {
            target_id: "agent-7".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("edit_file", r#"{"path":"a.rs"}"#, false),
        file_lineage("a.rs"),
        "single-path edit_file invalidates prior full reads of the same file"
    );
    assert_eq!(
        derive_lineage_key("edit_file", r#"{"path":"a.rs"}"#, true),
        LineageKey::None,
        "an errored edit_file never invalidates prior reads"
    );
}

#[test]
fn soft_seal_batches_are_capped_by_both_groups_and_tokens() {
    let policy = POLICY_ORDINARY_CHAT;
    let groups: Vec<TurnGroupSummary> = (1..=40)
        .map(|id| {
            group(
                id,
                vec![header(id, SpanRoleKind::Assistant, LineageKey::None)],
            )
        })
        .collect();
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(100);
    let outcome = reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        100_000,
        &policy,
    );
    let ticket = outcome
        .soft_seal_ticket
        .expect("40 unsealed groups trigger");
    assert_eq!(
        ticket.seal_seq_range,
        (1, 24),
        "the group cap bounds one background batch"
    );

    let wide_groups: Vec<TurnGroupSummary> = (1..=40)
        .map(|id| {
            group(
                id,
                vec![SpanHeader {
                    seq_no: id,
                    role: SpanRoleKind::Assistant,
                    lineage_key: LineageKey::None,
                    raw_token_cost: 1_000,
                    l1_token_cost: 1_000,
                }],
            )
        })
        .collect();
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(100);
    let outcome = reconcile_watermarks_on_commit(
        &mut meta,
        &RuleBoard::default(),
        &wide_groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
        100_000,
        &policy,
    );
    let ticket = outcome
        .soft_seal_ticket
        .expect("40 unsealed groups trigger");
    assert_eq!(
        ticket.seal_seq_range,
        (1, 12),
        "twelve outstanding 1,000-token groups exactly reach the 12,000-token cap"
    );
}

#[test]
fn era_eviction_is_both_count_and_token_bounded_and_never_writes_a_zero_seq() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.projected_era_id_upto = 10;
    evict_excess_eras(
        &mut meta,
        5_000,
        0,
        &mut |_| ArchiveTokenBreakdown {
            era_tokens: 14_000,
            episode_tokens: 0,
        },
        &mut |era_id| Some(era_id * 10),
    );
    assert_eq!(meta.evicted_era_upto, 6, "keep the newest four eras");
    assert_eq!(meta.evicted_seq_upto, 60);

    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.projected_era_id_upto = 64;
    evict_excess_eras(
        &mut meta,
        1_000,
        0,
        &mut |_| ArchiveTokenBreakdown::default(),
        &mut |_| None,
    );
    assert_eq!(
        meta.evicted_era_upto, 0,
        "an unpersisted era blocks eviction"
    );
    assert_eq!(meta.evicted_seq_upto, 0, "never render a bogus seq=1..=0");
}

#[test]
fn cold_resume_alignment_keeps_the_compiled_prefix_monotonic() {
    let mut rules = RuleBoard {
        revision: 3,
        ..RuleBoard::default()
    };
    rules.entries.insert(
        "deploy".to_owned(),
        RuleEntry {
            key: "deploy".to_owned(),
            active_value: Some("nightly".to_owned()),
            updated_at_revision: 3,
            updated_by_seq: 4,
        },
    );
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.latest_sealed_seq = 4;
    meta.projected_sealed_seq = 0;
    meta.latest_episode_id = 1;
    let groups: Vec<TurnGroupSummary> = (1..=4)
        .map(|id| group(id, vec![header(id, SpanRoleKind::User, LineageKey::None)]))
        .collect();
    settle_cold_resume_meta(
        &mut meta,
        &rules,
        &groups,
        10_000,
        |_| ArchiveTokenBreakdown::default(),
        |_| Some(0),
    );
    assert_eq!(meta.saved_l0_start_group, TurnGroupId(5));
    assert_eq!(
        meta.anchored_rules_snapshot
            .get("deploy")
            .map(String::as_str),
        Some("nightly")
    );

    let mut spans: Vec<SpanRecord> = (1..=4)
        .map(|seq| user(seq, seq, &format!("turn {seq}"), 10, 10))
        .collect();
    let first = compile(&meta, &rules, &[], &[], &spans);
    assert!(match &first.messages[1] {
        WireMessage::User { content, .. } => content.contains("deploy = nightly"),
        _ => false,
    });

    spans.push(user(5, 5, "resumed turn", 10, 10));
    let second = compile(&meta, &rules, &[], &[], &spans);
    assert_eq!(
        second.messages[..first.messages.len()],
        first.messages[..],
        "resumed round two extends exactly the round-one prompt prefix"
    );
}

#[test]
fn a_thousand_round_view_stays_within_the_read_budget() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(500);
    meta.latest_sealed_seq = 500;
    meta.projected_sealed_seq = 500;
    let spans: Vec<SpanRecord> = (1..=1_000)
        .map(|seq: SeqNo| {
            let group = seq.div_ceil(2);
            let role = if seq % 2 == 1 {
                SpanRole::User
            } else {
                SpanRole::Assistant
            };
            span(
                seq,
                group,
                role,
                &format!("round {seq} {}", "x".repeat(360)),
                100,
                10,
            )
        })
        .collect();
    // Warm the allocator and branch predictors once.
    let _ = compile(&meta, &RuleBoard::default(), &[], &[], &spans);
    let mut samples = Vec::with_capacity(100);
    for _ in 0..100 {
        let started = std::time::Instant::now();
        let view = compile(&meta, &RuleBoard::default(), &[], &[], &spans);
        samples.push(started.elapsed());
        assert_eq!(view.messages.len(), 1_001);
    }
    samples.sort();
    let p99 = samples[98];
    assert!(
        p99 < std::time::Duration::from_millis(1),
        "compile_view_readonly p99 = {p99:?}"
    );
}
