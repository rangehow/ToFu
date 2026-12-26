//! Behavioral integration suite for the unified context-ledger engine
//! (`tofu_compaction::context_ledger`).
//!
//! Uses a faithful, in-memory `BTreeMap`-backed [`LedgerStore`] matching
//! ascending lexicographic byte-order scans, reverse raw-key scans, prefix
//! retirement, compatibility archive mirrors, legacy `working_facts_v1` and
//! `compaction_archive` bridges, and targeted fault injection.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use tofu_compaction::context_ledger::context_compiler::{
    compile_view_readonly, select_query_bounds, CompileMode, CompiledContextView,
    LedgerQueryBounds, WireMessage, WireToolCall,
};
use tofu_compaction::context_ledger::fallback_seal::{
    synthesize_deterministic_episode, synthesize_deterministic_era,
};
use tofu_compaction::context_ledger::l1_skeleton::{
    build_l1_content_stub, build_passive_recall_attachment, calibrated_token_count,
    compact_tool_arguments_json, compute_dual_span_token_costs, derive_lineage_key,
    extract_error_diagnostics_window, utf8_prefix_by_bytes, utf8_suffix_by_bytes,
    DIAGNOSTICS_MAX_BYTES, RECALL_PAGE_MAX_BYTES, TOOL_ARGS_STUB_THRESHOLD_BYTES,
    TOOL_RESULT_STUB_THRESHOLD_BYTES, USER_ASSISTANT_STUB_THRESHOLD_BYTES,
};
use tofu_compaction::context_ledger::ops::{
    conversation_prefix, has_subframe_receipt, load_meta, load_rules, parse, read_span,
    reclaim_cold_horizon_span_blobs, reset_frame, slim_conversation_ledger, store_meta,
    term_prefix, tokenize, LedgerOp, LedgerOwner, LedgerSlimReport, StaleCasRejected,
    CONVERSATION_SCOPED_NAMESPACES, EPISODE_NAMESPACE, ERA_NAMESPACE, HEAD_NAMESPACE,
    META_NAMESPACE, RULE_BOARD_NAMESPACE, SPAN_META_NAMESPACE, SPAN_NAMESPACE, SPAN_TERM_NAMESPACE,
    SUBFRAME_RECEIPT_NAMESPACE,
};
use tofu_compaction::context_ledger::reconcile_watermarks::{
    compute_history_budget, effective_span_tokens, evict_excess_eras, hard_watermark,
    reconcile_watermarks_on_commit, resolve_span_render_mode, settle_cold_resume_meta,
    ArchiveTokenBreakdown, EraRollupTicket, LoopProjectionPolicy, SoftSealTicket, SpanHeader,
    SpanRenderMode, SpanRoleKind, TurnGroupSummary, ERA_EVICTION_BATCH, ERA_ROLLUP_BATCH_SIZE,
    FALLBACK_EPISODE_ESTIMATE_TOKENS, MAX_ACTIVE_ERAS, MICRO_RECEIPT_TOKEN_COST, MIN_ACTIVE_ERAS,
    POLICY_AUTOPILOT_WORKFLOW, POLICY_CODING_REACT, POLICY_ORDINARY_CHAT, POLICY_SUBAGENT_SWARM,
    SOFT_SEAL_MAX_GROUPS, SOFT_SEAL_MAX_TOKENS, SOFT_SEAL_MIN_GROUPS, TOMBSTONE_TOKEN_COST,
};
use tofu_compaction::context_ledger::span_ledger::{
    build_episode_span_slice, render_recall_span_page, ArchiveOrigin, EpisodeBlock, EraBlock,
    FrameId, FrameMeta, LineageKey, ReasoningBlock, RuleBoard, RuleEntry, SeqNo, SpanRecord,
    SpanRole, ToolCallSpec, TurnGroupId,
};
use tofu_compaction::context_ledger::{LedgerStore, LegacyArchiveMirror};

// ---------------------------------------------------------------------------
// In-memory BTreeMap-backed LedgerStore with fault injection & read spying
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum FaultTarget {
    ReadDoc(String),
    WriteDoc(String),
    DeleteDoc(String),
    ScanDocRange(String),
    HasAnyInPrefix(String),
    RetirePrefix(String),
    PutRaw(String),
    GetRawExists(String),
    ScanRawKeysReverse(String),
    DocLogicalBytes(String),
    ReadWorkingFacts,
    LatestLegacySummary,
    MirrorArchive,
    DeleteArchiveMirrors,
}

#[derive(Debug, Clone)]
struct InjectedFault {
    target: FaultTarget,
    skip_calls: usize,
    kind: io::ErrorKind,
    message: String,
}

#[derive(Debug, Default)]
struct MemoryLedgerStore {
    tenant_id: String,
    docs: BTreeMap<(String, String), (Value, u64)>,
    raw: BTreeMap<(String, String), Vec<u8>>,
    working_facts: BTreeMap<String, Value>,
    legacy_summaries: BTreeMap<String, String>,
    archive_mirrors: BTreeMap<String, LegacyArchiveMirror>,
    zero_logical_bytes_keys: BTreeSet<(String, String)>,
    doc_reads: Vec<(String, String)>,
    fault: Option<InjectedFault>,
}

impl MemoryLedgerStore {
    fn new(tenant_id: &str) -> Self {
        Self {
            tenant_id: tenant_id.to_owned(),
            ..Self::default()
        }
    }

    fn inject_fault(&mut self, target: FaultTarget, kind: io::ErrorKind, message: &str) {
        self.fault = Some(InjectedFault {
            target,
            skip_calls: 0,
            kind,
            message: message.to_owned(),
        });
    }

    fn inject_fault_after(
        &mut self,
        target: FaultTarget,
        skip_calls: usize,
        kind: io::ErrorKind,
        message: &str,
    ) {
        self.fault = Some(InjectedFault {
            target,
            skip_calls,
            kind,
            message: message.to_owned(),
        });
    }

    fn clear_fault(&mut self) {
        self.fault = None;
    }

    fn check_fault(&mut self, current: FaultTarget) -> io::Result<()> {
        let should_fire = match &mut self.fault {
            Some(fault) if fault.target == current => {
                if fault.skip_calls > 0 {
                    fault.skip_calls -= 1;
                    false
                } else {
                    true
                }
            }
            _ => false,
        };
        if should_fire {
            let fault = self.fault.take().expect("fault present");
            return Err(io::Error::new(fault.kind, fault.message));
        }
        Ok(())
    }

    fn doc_count_in(&self, namespace: &str) -> usize {
        self.docs
            .keys()
            .filter(|(ns, _)| ns.as_str() == namespace)
            .count()
    }

    fn raw_count_in(&self, namespace: &str) -> usize {
        self.raw
            .keys()
            .filter(|(ns, _)| ns.as_str() == namespace)
            .count()
    }

    fn read_count_in(&self, namespace: &str) -> usize {
        self.doc_reads
            .iter()
            .filter(|(ns, _)| ns.as_str() == namespace)
            .count()
    }

    fn clear_read_log(&mut self) {
        self.doc_reads.clear();
    }
}

impl LedgerStore for MemoryLedgerStore {
    fn tenant_id_str(&self) -> String {
        self.tenant_id.clone()
    }

    fn read_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<(Value, u64)>> {
        self.check_fault(FaultTarget::ReadDoc(namespace.to_owned()))?;
        self.doc_reads
            .push((namespace.to_owned(), logical_key.to_owned()));
        Ok(self
            .docs
            .get(&(namespace.to_owned(), logical_key.to_owned()))
            .cloned())
    }

    fn write_doc(
        &mut self,
        namespace: &str,
        logical_key: &str,
        value: &Value,
        _updated_at_ms: u64,
    ) -> io::Result<()> {
        self.check_fault(FaultTarget::WriteDoc(namespace.to_owned()))?;
        let key = (namespace.to_owned(), logical_key.to_owned());
        let next_ver = self
            .docs
            .get(&key)
            .map(|(_, ver)| ver.saturating_add(1))
            .unwrap_or(1);
        self.docs.insert(key, (value.clone(), next_ver));
        Ok(())
    }

    fn delete_doc(&mut self, namespace: &str, logical_key: &str) -> io::Result<()> {
        self.check_fault(FaultTarget::DeleteDoc(namespace.to_owned()))?;
        self.docs
            .remove(&(namespace.to_owned(), logical_key.to_owned()));
        Ok(())
    }

    fn scan_doc_range(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        logical_start: Option<&str>,
        logical_end: Option<&str>,
        maximum_bytes: usize,
    ) -> io::Result<Vec<(String, Value)>> {
        self.check_fault(FaultTarget::ScanDocRange(namespace.to_owned()))?;
        let mut results = Vec::new();
        for ((ns, key), (val, _)) in &self.docs {
            if ns.as_str() != namespace {
                continue;
            }
            if !logical_prefix.is_empty() && !key.starts_with(logical_prefix) {
                continue;
            }
            if let Some(start) = logical_start {
                if key.as_str() < start {
                    continue;
                }
            }
            if let Some(end) = logical_end {
                if key.as_str() >= end {
                    continue;
                }
            }
            let encoded_len = serde_json::to_vec(val)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?
                .len();
            if encoded_len > maximum_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stored ledger document exceeds scan maximum_bytes",
                ));
            }
            results.push((key.clone(), val.clone()));
        }
        Ok(results)
    }

    fn has_any_in_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<bool> {
        self.check_fault(FaultTarget::HasAnyInPrefix(namespace.to_owned()))?;
        let in_docs = self
            .docs
            .keys()
            .any(|(ns, key)| ns.as_str() == namespace && key.starts_with(logical_prefix));
        let in_raw = self
            .raw
            .keys()
            .any(|(ns, key)| ns.as_str() == namespace && key.starts_with(logical_prefix));
        Ok(in_docs || in_raw)
    }

    fn retire_prefix(&mut self, namespace: &str, logical_prefix: &str) -> io::Result<()> {
        self.check_fault(FaultTarget::RetirePrefix(namespace.to_owned()))?;
        self.docs
            .retain(|(ns, key), _| !(ns.as_str() == namespace && key.starts_with(logical_prefix)));
        self.raw
            .retain(|(ns, key), _| !(ns.as_str() == namespace && key.starts_with(logical_prefix)));
        Ok(())
    }

    fn put_raw(&mut self, namespace: &str, logical_key: &str, value: &[u8]) -> io::Result<()> {
        self.check_fault(FaultTarget::PutRaw(namespace.to_owned()))?;
        self.raw.insert(
            (namespace.to_owned(), logical_key.to_owned()),
            value.to_vec(),
        );
        Ok(())
    }

    fn get_raw_exists(&mut self, namespace: &str, logical_key: &str) -> io::Result<bool> {
        self.check_fault(FaultTarget::GetRawExists(namespace.to_owned()))?;
        Ok(self
            .raw
            .contains_key(&(namespace.to_owned(), logical_key.to_owned())))
    }

    fn scan_raw_keys_reverse(
        &mut self,
        namespace: &str,
        logical_prefix: &str,
        limit: usize,
    ) -> io::Result<Vec<String>> {
        self.check_fault(FaultTarget::ScanRawKeysReverse(namespace.to_owned()))?;
        let matching: Vec<String> = self
            .raw
            .keys()
            .filter(|(ns, key)| ns.as_str() == namespace && key.starts_with(logical_prefix))
            .map(|(_, key)| key.clone())
            .collect();
        Ok(matching.into_iter().rev().take(limit).collect())
    }

    fn doc_logical_bytes(&mut self, namespace: &str, logical_key: &str) -> io::Result<Option<u64>> {
        self.check_fault(FaultTarget::DocLogicalBytes(namespace.to_owned()))?;
        let key = (namespace.to_owned(), logical_key.to_owned());
        let Some((val, _)) = self.docs.get(&key) else {
            return Ok(None);
        };
        if self.zero_logical_bytes_keys.contains(&key) {
            return Ok(Some(0));
        }
        let bytes = serde_json::to_vec(val)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(Some(bytes.len() as u64))
    }

    fn read_working_facts_doc(&mut self, digest: &str) -> io::Result<Option<Value>> {
        self.check_fault(FaultTarget::ReadWorkingFacts)?;
        Ok(self.working_facts.get(digest).cloned())
    }

    fn latest_legacy_compaction_summary(
        &mut self,
        conversation_id: &str,
    ) -> io::Result<Option<String>> {
        self.check_fault(FaultTarget::LatestLegacySummary)?;
        Ok(self.legacy_summaries.get(conversation_id).cloned())
    }

    fn mirror_episode_archive(&mut self, mirror: LegacyArchiveMirror) -> io::Result<()> {
        self.check_fault(FaultTarget::MirrorArchive)?;
        self.archive_mirrors
            .insert(mirror.archive_id.clone(), mirror);
        Ok(())
    }

    fn delete_ledger_archive_mirrors(
        &mut self,
        conversation_id: &str,
        archive_ids: &BTreeSet<String>,
    ) -> io::Result<u64> {
        self.check_fault(FaultTarget::DeleteArchiveMirrors)?;
        let before = self.archive_mirrors.len();
        self.archive_mirrors.retain(|id, mirror| {
            !(mirror.conversation_id == conversation_id && archive_ids.contains(id))
        });
        Ok((before - self.archive_mirrors.len()) as u64)
    }
}

// ---------------------------------------------------------------------------
// Shared test helpers
// ---------------------------------------------------------------------------

const AUTH_OWNER: u64 = 42;
const CONV_ID: &str = "conv-ledger-001";

fn owner(conversation_id: &str, frame_id: u64) -> LedgerOwner {
    LedgerOwner {
        owner_user_id: AUTH_OWNER,
        conversation_id: conversation_id.to_owned(),
        frame_id: FrameId(frame_id),
    }
}

fn payload_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected JSON object payload, got {other:?}"),
    }
}

fn parse_op(operation: &str, payload: Value) -> LedgerOp {
    parse(operation, &payload_map(payload), AUTH_OWNER)
        .expect("parse must succeed")
        .expect("operation must be recognized")
}

fn exec_op(store: &mut MemoryLedgerStore, operation: &str, payload: Value) -> Value {
    let op = parse_op(operation, payload);
    op.execute_on(store).expect("execute_on must succeed")
}

fn make_span(seq: SeqNo, group: u64, role: SpanRole, content: &str) -> SpanRecord {
    let sha: [u8; 32] = Sha256::digest(content.as_bytes()).into();
    let stub = build_l1_content_stub(seq, &role, content, &sha);
    let raw_cost = calibrated_token_count(content).saturating_add(6);
    let l1_cost = calibrated_token_count(&stub).saturating_add(6);
    SpanRecord {
        owner_user_id: AUTH_OWNER,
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
        content_sha256: sha,
        tool_calls: Vec::new(),
        lineage_key: LineageKey::None,
        raw_token_cost: raw_cost,
        l1_stub_text: stub,
        l1_token_cost: l1_cost,
        created_at_ms: 1_000 + seq,
    }
}

fn make_header(
    seq_no: SeqNo,
    role: SpanRoleKind,
    lineage_key: LineageKey,
    raw_token_cost: u32,
    l1_token_cost: u32,
) -> SpanHeader {
    SpanHeader {
        seq_no,
        role,
        lineage_key,
        raw_token_cost,
        l1_token_cost,
    }
}

fn make_group(group_id: u64, spans: Vec<SpanHeader>) -> TurnGroupSummary {
    let first_seq = spans.first().map(|s| s.seq_no).unwrap_or(0);
    let last_seq = spans.last().map(|s| s.seq_no).unwrap_or(0);
    TurnGroupSummary {
        group_id: TurnGroupId(group_id),
        first_seq,
        last_seq,
        spans,
    }
}

fn working_facts_digest(owner_id: u64, tenant_val: Value, conversation_id: &str) -> String {
    let encoded = serde_json::to_string(&json!([owner_id, tenant_val, conversation_id]))
        .expect("tuple encodes");
    let digest = Sha256::digest(encoded.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(hex, "{byte:02x}").expect("write to String");
    }
    hex
}

fn frame_doc_key(conversation_id: &str, frame_id: u64) -> String {
    format!(
        "{}{:016x}",
        conversation_prefix(conversation_id).expect("valid prefix"),
        frame_id
    )
}

fn span_doc_key(conversation_id: &str, frame_id: u64, seq_no: SeqNo) -> String {
    format!(
        "{}{:016x}",
        frame_doc_key(conversation_id, frame_id),
        seq_no
    )
}

fn valid_episode_payload(start: SeqNo, end: SeqNo, narrative: &str) -> Value {
    json!({
        "schema_version": "tofu.episode-seal/v1",
        "covered_seq_start": start,
        "covered_seq_end": end,
        "objective_narrative": narrative,
        "pinned_decisions": ["Use deterministic ledger", "use deterministic ledger"],
        "rejected_alternatives": ["In-place mutation"],
        "touched_files_and_symbols": ["packages/tofu-compaction/src/context_ledger/ops.rs"],
        "unresolved_threads": ["Audit cold-horizon slimming"],
        "anchor_terms": ["LedgerStore", "ledgerstore", "watermarks"],
    })
}

fn valid_era_payload(start_ep: u64, end_ep: u64, summary: &str) -> Value {
    json!({
        "schema_version": "tofu.era-rollup/v1",
        "covered_episode_start": start_ep,
        "covered_episode_end": end_ep,
        "macro_summary": summary,
        "global_milestones": ["Milestone A", "milestone a", "Milestone B"],
        "anchor_terms": ["era_rollup", "ledger"],
    })
}

// ===========================================================================
// 1. span_ledger.rs — RuleBoard, FrameMeta, paging recall, episode slices
// ===========================================================================

#[test]
fn span_ledger_rule_board_mutations_and_snapshot_stability() {
    let mut board = RuleBoard::default();
    assert_eq!(board.revision, 0);
    assert!(board.active_snapshot().is_empty());

    // Removing absent key is a no-op and preserves revision.
    assert!(!board.mutate("missing_key", None, 1));
    assert!(!board.mutate("missing_key", Some(String::new()), 1));
    assert_eq!(board.revision, 0);

    // Setting new key bumps revision and updates snapshot.
    assert!(board.mutate("lang", Some("rust".to_owned()), 5));
    assert_eq!(board.revision, 1);
    assert_eq!(board.entries["lang"].updated_at_revision, 1);
    assert_eq!(board.entries["lang"].updated_by_seq, 5);
    assert_eq!(
        board.active_snapshot(),
        BTreeMap::from([("lang".to_owned(), "rust".to_owned())])
    );

    // Idempotent set keeps revision stable so cache prefixes stay hot.
    assert!(!board.mutate("lang", Some("rust".to_owned()), 6));
    assert_eq!(board.revision, 1);

    // Updating value bumps revision and seq.
    assert!(board.mutate("lang", Some("rust-2021".to_owned()), 9));
    assert_eq!(board.revision, 2);
    assert_eq!(board.entries["lang"].updated_by_seq, 9);

    // Empty string acts as removal and bumps revision.
    assert!(board.mutate("lang", Some(String::new()), 10));
    assert_eq!(board.revision, 3);
    assert!(board.entries.is_empty());
    assert!(board.active_snapshot().is_empty());

    // FrameMeta defaults and ordering of IDs.
    let meta = FrameMeta::new(FrameId(3), Some(FrameId(0)));
    assert_eq!(meta.frame_id, FrameId(3));
    assert_eq!(meta.parent_frame, Some(FrameId(0)));
    assert_eq!(meta.saved_l0_start_group, TurnGroupId(1));
    assert_eq!(meta.latest_sealed_seq, 0);
    assert!(FrameId(0) < FrameId(3));
    assert!(TurnGroupId(1) < TurnGroupId(2));
}

#[test]
fn span_ledger_recall_span_page_pagination_utf8_and_keyword_search() {
    // 1. Multi-span rendering with tool calls, trailing/non-trailing newlines, and EOF.
    let mut s1 = make_span(1, 1, SpanRole::Assistant, "Running diagnostics");
    s1.tool_calls = vec![ToolCallSpec {
        id: "call_9".to_owned(),
        name: "run_command".to_owned(),
        arguments_json: r#"{"command":"cargo test"}"#.to_owned(),
        arguments_l1_json: r#"{"command":"cargo test"}"#.to_owned(),
    }];
    let s2 = make_span(
        2,
        1,
        SpanRole::ToolResult {
            tool_call_id: "call_9".to_owned(),
            tool_name: "run_command".to_owned(),
            is_error: false,
        },
        "line-a\nNeedleToken found here\nline-b\nline-c\n",
    );
    let page = render_recall_span_page(&[s1.clone(), s2.clone()], 0, None);
    assert!(page.contains("=== [Span seq=1 frame=0 role=Assistant] ==="));
    assert!(page.contains("ToolCall id=call_9 name=run_command args={\"command\":\"cargo test\"}"));
    assert!(page.contains("NeedleToken found here"));
    assert!(page.contains("[EOF: bytes 0.."));

    // Out-of-bounds offset reports EOF cleanly.
    let eof = render_recall_span_page(std::slice::from_ref(&s1), 99_999, None);
    assert!(eof.starts_with("[EOF: byte_offset=99999 >= total_bytes="));

    // Whitespace-only keyword filter falls back to normal pagination.
    let ws_filter = render_recall_span_page(std::slice::from_ref(&s2), 0, Some("   "));
    assert!(ws_filter.contains("[EOF: bytes 0.."));

    // Case-insensitive keyword match and no-match message.
    let kw_hit = render_recall_span_page(&[s1.clone(), s2.clone()], 0, Some("needletoken"));
    assert!(kw_hit.contains("NeedleToken found here"));
    assert!(kw_hit.contains("---\n"));
    let kw_miss = render_recall_span_page(&[s1, s2], 0, Some("does_not_exist_xyz"));
    assert!(kw_miss.contains("[No lines matched keyword_filter=\"does_not_exist_xyz\""));

    // 2. Large multi-page UTF-8 payload (> 16 KiB) with mid-character byte_offset.
    let cjk_body = "中文日志记录条目\n".repeat(1_200); // > 30 KiB
    let big_span = make_span(3, 2, SpanRole::User, &cjk_body);
    let p1 = render_recall_span_page(std::slice::from_ref(&big_span), 0, None);
    assert!(p1.contains("call recall_span(..., byte_offset="));
    assert!(p1.len() <= RECALL_PAGE_MAX_BYTES + 256);

    // Mid-char byte_offset inside a 3-byte UTF-8 sequence does not panic.
    let header_len = "=== [Span seq=3 frame=0 role=User] ===\n".len();
    let mid_char = render_recall_span_page(std::slice::from_ref(&big_span), header_len + 1, None);
    assert!(mid_char.starts_with("文日志记录条目"));

    // 3. Keyword filter capped at 16 KiB when thousands of lines match.
    let repeated_match = (0..1_200)
        .map(|i| format!("match_target_line_{i:04} payload_padding_xxxxxxxxxxxx"))
        .collect::<Vec<_>>()
        .join("\n");
    let cap_span = make_span(4, 3, SpanRole::User, &repeated_match);
    let capped = render_recall_span_page(&[cap_span], 0, Some("match_target"));
    assert!(capped.ends_with("[Keyword match output capped at 16KiB]"));
}

#[test]
fn span_ledger_episode_span_slice_roles_bounds_and_single_oversized_group_progress() {
    // Empty slice produces zero end seq and non-truncated result.
    let empty = build_episode_span_slice(&[], 4096);
    assert!(empty.items.is_empty());
    assert_eq!(empty.actual_seq_end, 0);
    assert!(!empty.truncated);

    // All 4 roles map cleanly and clip oversized stubs / tool_calls_l1 safely on UTF-8.
    let long_utf8 = "测".repeat(2_000); // 6,000 bytes > 4096
    let mut u = make_span(1, 1, SpanRole::User, &long_utf8);
    u.l1_stub_text = long_utf8.clone();
    let mut a = make_span(2, 1, SpanRole::Assistant, "");
    a.tool_calls = vec![ToolCallSpec {
        id: "tc1".to_owned(),
        name: "edit_file".to_owned(),
        arguments_json: "{}".to_owned(),
        arguments_l1_json: "あ".repeat(500), // 1,500 bytes > 1024
    }];
    let t = make_span(
        3,
        1,
        SpanRole::ToolResult {
            tool_call_id: "tc1".to_owned(),
            tool_name: "edit_file".to_owned(),
            is_error: true,
        },
        "failed to patch",
    );
    let r = make_span(
        4,
        2,
        SpanRole::SubFrameReceipt {
            child_frame: FrameId(7),
        },
        "child done",
    );

    // First group alone exceeds budget=100, yet the entire first group is returned for progress,
    // and the second group is truncated on the group boundary.
    let slice = build_episode_span_slice(&[u, a, t, r], 100);
    assert!(slice.truncated);
    assert_eq!(slice.actual_seq_end, 3);
    assert_eq!(slice.items.len(), 3);
    assert_eq!(slice.items[0].role_tag, "user");
    assert!(slice.items[0].l1_stub_text.len() <= 4096);
    assert_eq!(slice.items[1].role_tag, "assistant");
    assert!(slice.items[1].tool_calls_l1[0].1.len() <= 1024);
    assert_eq!(slice.items[2].role_tag, "tool_result");
    assert_eq!(slice.items[2].tool_name.as_deref(), Some("edit_file"));
    assert!(slice.items[2].is_error);

    // Unbounded slice includes the subframe_receipt group too.
    let r2 = make_span(
        4,
        2,
        SpanRole::SubFrameReceipt {
            child_frame: FrameId(7),
        },
        "child done",
    );
    let full = build_episode_span_slice(&[r2], 65_536);
    assert!(!full.truncated);
    assert_eq!(full.actual_seq_end, 4);
    assert_eq!(full.items[0].role_tag, "subframe_receipt");
}

// ===========================================================================
// 2. l1_skeleton.rs — UTF-8 slicing, tokens, lineage, arg compaction, stubs
// ===========================================================================

#[test]
fn l1_skeleton_utf8_boundaries_and_calibrated_tokens() {
    let sample = "a中🚀z"; // 1 + 3 + 4 + 1 = 9 bytes
    assert_eq!(utf8_prefix_by_bytes(sample, 0), "");
    assert_eq!(utf8_prefix_by_bytes(sample, 2), "a");
    assert_eq!(utf8_prefix_by_bytes(sample, 4), "a中");
    assert_eq!(utf8_prefix_by_bytes(sample, 7), "a中");
    assert_eq!(utf8_prefix_by_bytes(sample, 8), "a中🚀");
    assert_eq!(utf8_prefix_by_bytes(sample, 99), sample);

    assert_eq!(utf8_suffix_by_bytes(sample, 0), "");
    assert_eq!(utf8_suffix_by_bytes(sample, 1), "z");
    assert_eq!(utf8_suffix_by_bytes(sample, 4), "z");
    assert_eq!(utf8_suffix_by_bytes(sample, 5), "🚀z");
    assert_eq!(utf8_suffix_by_bytes(sample, 8), "中🚀z");
    assert_eq!(utf8_suffix_by_bytes(sample, 99), sample);

    assert_eq!(calibrated_token_count(""), 0);
    assert_eq!(calibrated_token_count("a"), 1);
    assert_eq!(calibrated_token_count("abcd"), 1);
    assert_eq!(calibrated_token_count("abcde"), 2);
    assert_eq!(calibrated_token_count("中"), 2);
    assert_eq!(calibrated_token_count("中文"), 3);
    assert_eq!(calibrated_token_count("abcd中文"), 4);
}

#[test]
fn l1_skeleton_lineage_key_covers_all_tools_and_partial_guards() {
    // Malformed JSON and unknown tools yield None.
    assert_eq!(
        derive_lineage_key("read_file", "{bad", false),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key("unknown_tool", "{}", false),
        LineageKey::None
    );

    // Null slice key is NOT partial, while non-null slice keys block lineage.
    assert_eq!(
        derive_lineage_key("read_file", r#"{"path":"./a.rs","offset":null}"#, false),
        LineageKey::FileFullRead {
            normalized_path: "a.rs".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("read_file", r#"{"path":"./a.rs","start_line":10}"#, false),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key("read_file", r#"{"path":""}"#, false),
        LineageKey::None
    );

    // edit_file edge cases: empty edits fallback, top-level path fallback, missing path.
    assert_eq!(
        derive_lineage_key("edit_file", r#"{"target_file":"./x.rs","edits":[]}"#, false),
        LineageKey::FileFullRead {
            normalized_path: "x.rs".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("edit_file", r#"{"edits":[{"target":"a"}]}"#, false),
        LineageKey::None
    );

    // Directory snapshots.
    assert_eq!(
        derive_lineage_key("list_dir", r#"{"path":"./src"}"#, false),
        LineageKey::DirectorySnapshot {
            normalized_path: "src".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("list_files", r#"{"filepath":"./src","page":2}"#, false),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key("list_dir", "{}", false),
        LineageKey::None
    );

    // Scoped status & swarm tools.
    assert_eq!(
        derive_lineage_key("git_status", r#"{"cwd":"./packages"}"#, false),
        LineageKey::StatusPoll {
            target_id: "git_status:packages".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key(
            "git_diff",
            r#"{"cached":true,"base":"main","cwd":"./src"}"#,
            false
        ),
        LineageKey::StatusPoll {
            target_id: "git_diff:true:main:src".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("topology_board", r#"{"project_id":"proj-1"}"#, false),
        LineageKey::StatusPoll {
            target_id: "topology_board:proj-1".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("get_project_workers", "{}", false),
        LineageKey::StatusPoll {
            target_id: "get_project_workers".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("get_conversation_status", "{}", false),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key(
            "get_agent_result",
            r#"{"agent_id":"w1","swarm_run_id":"run-9"}"#,
            false
        ),
        LineageKey::StatusPoll {
            target_id: "get_agent_result:run-9:w1".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key(
            "get_agent_result",
            r#"{"agent_ids":["b","a","b",""]}"#,
            false
        ),
        LineageKey::StatusPoll {
            target_id: "get_agent_result:a,b".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("get_agent_result", r#"{"swarm_key":"sw-1"}"#, false),
        LineageKey::StatusPoll {
            target_id: "get_agent_result:sw-1".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("get_agent_result", "{}", false),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key("subagent_status", r#"{"agent_id":"sub-7"}"#, false),
        LineageKey::StatusPoll {
            target_id: "sub-7".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("research_status", r#"{"target_id":"res-2"}"#, false),
        LineageKey::StatusPoll {
            target_id: "res-2".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key("research_status", "{}", false),
        LineageKey::None
    );
}

#[test]
fn l1_skeleton_compact_tool_arguments_json_all_tiers_remain_valid_json() {
    // 1. Short JSON passes through untouched.
    let short = r#"{"path":"src/lib.rs","content":"ok"}"#;
    assert!(short.len() <= TOOL_ARGS_STUB_THRESHOLD_BYTES);
    assert_eq!(compact_tool_arguments_json(short, 5), short);

    // 2. Oversized object with preserved meta key + big non-meta string + large array (>8 items)
    //    compacts cleanly into <= 1536 bytes of legal JSON.
    let meta_path = format!("packages/{}/file.rs", "a".repeat(300)); // 317 bytes <= 512 preserved
    let big_body = "x".repeat(2_000);
    let items: Vec<Value> = (0..12).map(|i| json!(i)).collect();
    let medium_obj = json!({
        "path": meta_path,
        "content": big_body,
        "small_arr": [1, 2, 3],
        "big_arr": items,
    })
    .to_string();
    assert!(medium_obj.len() > TOOL_ARGS_STUB_THRESHOLD_BYTES);
    let compacted = compact_tool_arguments_json(&medium_obj, 12);
    assert!(compacted.len() <= 1536);
    let parsed: Value =
        serde_json::from_str(&compacted).expect("compacted args must be valid JSON");
    assert_eq!(parsed["path"].as_str(), Some(meta_path.as_str()));
    assert!(parsed["content"]
        .as_str()
        .expect("content string")
        .contains("recall_span(seq_start=12, seq_end=12)"));
    let arr = parsed["big_arr"].as_array().expect("big_arr array");
    assert_eq!(arr.len(), 7); // 4 head + 1 marker + 2 tail
    assert!(arr[4]
        .as_str()
        .expect("omitted marker")
        .contains("omitted 6 items"));

    // 3. Huge multi-key object whose recursive compaction STILL exceeds 1536 bytes
    //    uses strict schema-preserving compaction: keeps preserved meta keys plus
    //    as many real keys as fit within 1536 bytes, and NEVER invents synthetic
    //    pseudo-parameters (`_l1_omitted_bytes`, `_recall_hint`, `_l1_truncated_raw_args`).
    let mut huge_map = Map::new();
    huge_map.insert(
        "path".to_owned(),
        json!("packages/tofu-compaction/src/lib.rs"),
    );
    huge_map.insert("command".to_owned(), json!("cargo test --locked"));
    for i in 0..40 {
        huge_map.insert(format!("field_{i:02}"), json!("v".repeat(200)));
    }
    let huge_json = Value::Object(huge_map).to_string();
    let minimal = compact_tool_arguments_json(&huge_json, 44);
    assert!(
        minimal.len() <= 1536,
        "strict compaction must stay bounded: len={}",
        minimal.len()
    );
    let min_val: Value =
        serde_json::from_str(&minimal).expect("strict fallback must be valid JSON");
    let min_obj = min_val.as_object().expect("strict fallback must be object");
    assert_eq!(
        min_obj["path"].as_str(),
        Some("packages/tofu-compaction/src/lib.rs")
    );
    assert_eq!(min_obj["command"].as_str(), Some("cargo test --locked"));
    assert!(
        min_obj.contains_key("field_00"),
        "real original schema keys must remain preserved"
    );
    assert!(
        !min_obj.contains_key("_l1_omitted_bytes")
            && !min_obj.contains_key("_recall_hint")
            && !min_obj.contains_key("_l1_truncated_raw_args"),
        "synthetic L1 pseudo-keys must never be injected into tool_calls arguments: {minimal}"
    );
    assert!(
        minimal.contains("recall_span(seq_start=44, seq_end=44)"),
        "recall provenance must be carried inside an original field value: {minimal}"
    );

    // 4. Oversized malformed (non-JSON) raw argument text collapses to `{}`
    //    instead of fabricating fake parameter names.
    let broken_raw = format!("{{\"broken\": \"{}\"", "z".repeat(1_500));
    let raw_fallback = compact_tool_arguments_json(&broken_raw, 99);
    let fb_val: Value =
        serde_json::from_str(&raw_fallback).expect("raw fallback must be valid JSON");
    assert_eq!(fb_val, json!({}));
}

#[test]
fn l1_and_cold_resume_preserve_gemini_tool_call_signatures_while_stripping_prose() {
    let mut store = MemoryLedgerStore::default();
    // Turn 1: user + assistant with Gemini thought_signature + tool result.
    exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 1000,
            "b_hist_tokens": 20_000,
            "policy": "coding_react",
            "spans": [
                {"role": "user", "content_text": "Inspect lib.rs"},
                {
                    "role": "assistant",
                    "content_text": "Reading lib.rs",
                    "reasoning_blocks": [
                        {
                            "text": "Verbose turn-1 thinking prose that should be stripped on L1",
                            "signature": "CiQB-real-gemini-sig-turn1",
                            "redacted_data": null,
                            "provider_hint": "gemini"
                        },
                        {
                            "text": null,
                            "signature": null,
                            "redacted_data": "{\"google\":{\"thought_signature\":\"CiQB-call2-sig\"}}",
                            "provider_hint": "tool-call-extra:call_2"
                        }
                    ],
                    "tool_calls": [
                        {"id": "call_1", "name": "read_file", "arguments_json": "{\"path\":\"src/lib.rs\"}"},
                        {"id": "call_2", "name": "read_file", "arguments_json": "{\"path\":\"Cargo.toml\"}"}
                    ]
                },
                {
                    "role": "tool_result",
                    "tool_call_id": "call_1",
                    "tool_name": "read_file",
                    "is_error": false,
                    "content_text": "fn main() {}"
                },
                {
                    "role": "tool_result",
                    "tool_call_id": "call_2",
                    "tool_name": "read_file",
                    "is_error": false,
                    "content_text": "[package]"
                }
            ]
        }),
    );

    // Cold-resume settles prior groups to L1Stub (moving saved_l0_start_group forward).
    exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "settle_cold_resume",
            "idempotency_key": "attempt-resume-1",
            "created_at_ms": 1_500,
            "b_hist_tokens": 20_000
        }),
    );

    // Turn 2 user message pushes Turn 1 behind `last_user_wire_seq`.
    exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 2000,
            "b_hist_tokens": 20_000,
            "policy": "coding_react",
            "spans": [
                {"role": "user", "content_text": "Continue editing"}
            ]
        }),
    );

    // CompileView in Normal mode must preserve Turn 1's Gemini signatures inline
    // (zero full blob reads!) while stripping bulky thinking prose.
    store.clear_read_log();
    let view_val = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "mode": "normal",
            "system_prompt": "sys"
        }),
    );
    let view: CompiledContextView = serde_json::from_value(view_val).expect("compiled view");
    let assistant_blocks = view
        .messages
        .iter()
        .find_map(|m| match m {
            WireMessage::Assistant {
                reasoning_blocks, ..
            } => Some(reasoning_blocks),
            _ => None,
        })
        .expect("assistant message in view");
    assert_eq!(assistant_blocks.len(), 2);
    assert_eq!(
        assistant_blocks[0].text, None,
        "bulky L1 thinking prose must stay stripped"
    );
    assert_eq!(
        assistant_blocks[0].signature.as_deref(),
        Some("CiQB-real-gemini-sig-turn1")
    );
    assert_eq!(assistant_blocks[0].provider_hint.as_deref(), Some("gemini"));
    assert_eq!(
        assistant_blocks[1].provider_hint.as_deref(),
        Some("tool-call-extra:call_2")
    );
    assert_eq!(
        store.read_count_in(SPAN_NAMESPACE),
        1,
        "only the new L0 user span should read a full blob; L1 Gemini signatures stay inline"
    );
}

#[test]
fn l1_skeleton_diagnostics_window_and_content_stubs_all_roles() {
    // Empty and clean logs produce empty diagnostic windows.
    assert_eq!(
        extract_error_diagnostics_window("", DIAGNOSTICS_MAX_BYTES),
        ""
    );
    assert_eq!(
        extract_error_diagnostics_window("all checks ok\nfinished\n", DIAGNOSTICS_MAX_BYTES),
        ""
    );

    // Disjoint diagnostic anchors merge adjacent windows and separate distant ones with "...".
    let mut log_lines = vec!["boot line".to_owned()];
    log_lines.push("ERROR: disk read timeout".to_owned());
    for i in 0..12 {
        log_lines.push(format!("filler line {i}"));
    }
    log_lines.push("Traceback (most recent call last):".to_owned());
    log_lines.push("  File \"worker.py\", line 10, in run".to_owned());
    log_lines.push("    raise ValueError('bad state')".to_owned());
    log_lines.push("ValueError: bad state".to_owned());
    log_lines.push(String::new());
    log_lines.push("summary exit=1".to_owned());
    let log_text = log_lines.join("\n");

    let diag = extract_error_diagnostics_window(&log_text, DIAGNOSTICS_MAX_BYTES);
    assert!(diag.contains("ERROR: disk read timeout"));
    assert!(diag.contains("  ...\n"));
    assert!(diag.contains("ValueError: bad state"));
    assert!(diag.contains("summary exit=1"));

    // Tight max_bytes caps output cleanly.
    let tiny_diag = extract_error_diagnostics_window(&log_text, 64);
    assert!(tiny_diag.len() <= 64);
    assert!(tiny_diag.contains("L1:"));

    // build_l1_content_stub: User / Assistant / SubFrameReceipt under and over 2048B.
    let sha = [0xab_u8; 32];
    let short_user = "hello user";
    assert_eq!(
        build_l1_content_stub(1, &SpanRole::User, short_user, &sha),
        short_user
    );
    let long_assistant = format!(
        "HEAD-{}-TAIL",
        "m".repeat(USER_ASSISTANT_STUB_THRESHOLD_BYTES + 400)
    );
    let stub_a = build_l1_content_stub(7, &SpanRole::Assistant, &long_assistant, &sha);
    assert!(stub_a.starts_with("HEAD-"));
    assert!(stub_a.contains("[L1 Stub: omitted "));
    assert!(stub_a.contains("call recall_span(seq_start=7, seq_end=7)"));
    assert!(stub_a.ends_with("-TAIL"));

    // ToolResult under 768B passes through verbatim.
    let tool_ok_role = SpanRole::ToolResult {
        tool_call_id: "c1".to_owned(),
        tool_name: "run_command".to_owned(),
        is_error: false,
    };
    let short_tool = "passed 12 tests";
    assert!(short_tool.len() <= TOOL_RESULT_STUB_THRESHOLD_BYTES);
    assert_eq!(
        build_l1_content_stub(8, &tool_ok_role, short_tool, &sha),
        short_tool
    );

    // Oversized OK tool result -> ToolReceipt without DIAGNOSTICS, with short sha256 hex.
    let long_ok_tool = (0..40)
        .map(|i| format!("ok output line {i:02} {}", "x".repeat(30)))
        .collect::<Vec<_>>()
        .join("\n");
    let ok_receipt = build_l1_content_stub(9, &tool_ok_role, &long_ok_tool, &sha);
    assert!(ok_receipt.contains("[ToolReceipt seq=9 tool=run_command status=ok"));
    assert!(ok_receipt.contains("sha256=abababababab]"));
    assert!(ok_receipt.contains("--- HEAD ---"));
    assert!(!ok_receipt.contains("--- DIAGNOSTICS ---"));
    assert!(ok_receipt.contains("--- TAIL ---"));
    assert!(ok_receipt.contains("byte_offset=0)"));

    // Oversized ERROR tool result WITH diagnostics vs WITHOUT keywords.
    let tool_err_role = SpanRole::ToolResult {
        tool_call_id: "c2".to_owned(),
        tool_name: "cargo_test".to_owned(),
        is_error: true,
    };
    let long_err_diag = format!("{long_ok_tool}\nFATAL: invariant broken\nexit status 101");
    let err_receipt = build_l1_content_stub(10, &tool_err_role, &long_err_diag, &sha);
    assert!(err_receipt.contains("status=err"));
    assert!(err_receipt.contains("--- DIAGNOSTICS ---"));
    assert!(err_receipt.contains("FATAL: invariant broken"));

    let err_no_kw_receipt = build_l1_content_stub(11, &tool_err_role, &long_ok_tool, &sha);
    assert!(err_no_kw_receipt.contains("status=err"));
    assert!(!err_no_kw_receipt.contains("--- DIAGNOSTICS ---"));
}

#[test]
fn l1_skeleton_passive_recall_and_dual_token_costs() {
    assert_eq!(build_passive_recall_attachment(&[], 1024), None);

    let blank = make_span(1, 1, SpanRole::User, "   \n  ");
    assert_eq!(
        build_passive_recall_attachment(std::slice::from_ref(&blank), 1024),
        None
    );

    let c1 = make_span(2, 1, SpanRole::User, "first archived fact");
    let c2 = make_span(3, 1, SpanRole::Assistant, "second archived fact");
    assert_eq!(
        build_passive_recall_attachment(std::slice::from_ref(&c1), 0),
        None
    );

    let attached = build_passive_recall_attachment(&[blank, c1.clone(), c2.clone()], 500)
        .expect("attachment built");
    assert!(attached.starts_with("<recalled_archive_evidence"));
    assert!(attached.contains("[seq=2] first archived fact"));
    assert!(attached.contains("[seq=3] second archived fact"));
    assert!(attached.ends_with("</recalled_archive_evidence>"));

    // Tight byte cap includes first entry and breaks before second.
    let tight = build_passive_recall_attachment(&[c1, c2], 32).expect("first fits");
    assert!(tight.contains("[seq=2]"));
    assert!(!tight.contains("[seq=3]"));

    // Dual token cost accounts for L0 attachment, reasoning (text + sig + redacted), and tools.
    let reasoning = vec![ReasoningBlock {
        text: Some("deep chain of thought".to_owned()),
        signature: Some("sig_0123456789abcdef".to_owned()),
        redacted_data: Some("redacted_payload_data".to_owned()),
        provider_hint: Some("anthropic".to_owned()),
    }];
    let calls = vec![ToolCallSpec {
        id: "call_1".to_owned(),
        name: "write_file".to_owned(),
        arguments_json: format!(r#"{{"path":"a.rs","content":"{}"}}"#, "x".repeat(400)),
        arguments_l1_json: r#"{"path":"a.rs"}"#.to_owned(),
    }];
    let (raw_cost, l1_cost) = compute_dual_span_token_costs(
        &"full body ".repeat(100),
        Some(&attached),
        "short stub",
        &reasoning,
        &calls,
        calibrated_token_count,
    );
    assert!(raw_cost > l1_cost);
    assert!(l1_cost >= 6 + calibrated_token_count("short stub"));
}

// ===========================================================================
// 3. reconcile_watermarks.rs — policy, watermarks, eviction, cold resume
// ===========================================================================

#[test]
fn reconcile_policy_validation_budgets_and_render_mode_precedence() {
    for preset in [
        POLICY_ORDINARY_CHAT,
        POLICY_CODING_REACT,
        POLICY_AUTOPILOT_WORKFLOW,
        POLICY_SUBAGENT_SWARM,
    ] {
        assert_eq!(preset.validate(), Ok(()));
    }

    let neg = LoopProjectionPolicy {
        archive_budget_ratio: -0.1,
        ..POLICY_CODING_REACT
    };
    assert_eq!(neg.validate(), Err("ratios must be non-negative"));

    let zero_l0 = LoopProjectionPolicy {
        l0_high_watermark_ratio: 0.0,
        l0_low_watermark_ratio: 0.0,
        ..POLICY_CODING_REACT
    };
    let zero_err = zero_l0.validate().unwrap_err();
    assert!(zero_err.contains("ColdHandoff"));

    let inverted_l0 = LoopProjectionPolicy {
        l0_low_watermark_ratio: 0.70,
        l0_high_watermark_ratio: 0.60,
        ..POLICY_CODING_REACT
    };
    assert_eq!(inverted_l0.validate(), Err("l0_low cannot exceed l0_high"));

    let overflow_sum = LoopProjectionPolicy {
        archive_budget_ratio: 0.40,
        l1_budget_ratio: 0.40,
        l0_high_watermark_ratio: 0.40,
        ..POLICY_CODING_REACT
    };
    assert_eq!(
        overflow_sum.validate(),
        Err("archive + l1 + l0_high must be <= 1.0")
    );

    // Budget floor at 4096 and hard watermark at 85%.
    assert_eq!(compute_history_budget(2_000, 10_000, 4_000, 1_200), 4096);
    assert_eq!(
        compute_history_budget(200_000, 10_000, 16_000, 1_200),
        200_000 - (10_000 + 16_000 + 1_200 + 4_000)
    );
    assert_eq!(hard_watermark(100_000), 85_000);

    // ArchiveTokenBreakdown total saturates cleanly.
    let bd = ArchiveTokenBreakdown {
        era_tokens: u32::MAX,
        episode_tokens: 100,
    };
    assert_eq!(bd.total(), u32::MAX);

    // Render mode precedence: MicroReceipt > Tombstone > L1Stub > L0Verbatim.
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(3);
    let hdr = make_header(10, SpanRoleKind::ToolResult, LineageKey::None, 500, 120);

    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(3), 10),
        SpanRenderMode::L0Verbatim
    );
    assert_eq!(effective_span_tokens(&meta, TurnGroupId(3), &hdr), 500);

    // Below saved_l0_start_group -> L1Stub.
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(2), 10),
        SpanRenderMode::L1Stub
    );
    assert_eq!(effective_span_tokens(&meta, TurnGroupId(2), &hdr), 120);

    // Forced stub inside L0 group -> L1Stub.
    meta.forced_stub_seqs.insert(10);
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(3), 10),
        SpanRenderMode::L1Stub
    );

    // Tombstone overrides L1Stub.
    meta.pinned_tombstones.insert(10, 25);
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(3), 10),
        SpanRenderMode::Tombstone { newer_seq: 25 }
    );
    assert_eq!(
        effective_span_tokens(&meta, TurnGroupId(3), &hdr),
        TOMBSTONE_TOKEN_COST
    );

    // MicroReceipt overrides Tombstone and L1Stub.
    meta.forced_micro_stub_seqs.insert(10);
    assert_eq!(
        resolve_span_render_mode(&meta, TurnGroupId(3), 10),
        SpanRenderMode::MicroReceipt
    );
    assert_eq!(
        effective_span_tokens(&meta, TurnGroupId(3), &hdr),
        MICRO_RECEIPT_TOKEN_COST
    );
}

#[test]
fn reconcile_evict_excess_eras_dual_condition_and_missing_end_seq_guard() {
    // 1. Respects MIN_ACTIVE_ERAS even when tokens exceed archive cap.
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.projected_era_id_upto = MIN_ACTIVE_ERAS;
    evict_excess_eras(
        &mut meta,
        100,
        0,
        &mut |_| ArchiveTokenBreakdown {
            era_tokens: 5_000,
            episode_tokens: 0,
        },
        &mut |era| Some(era * 100),
    );
    assert_eq!(meta.evicted_era_upto, 0);
    assert_eq!(meta.evicted_seq_upto, 0);

    // 2. Evicts in ERA_EVICTION_BATCH chunks when active eras exceed MAX_ACTIVE_ERAS.
    meta.projected_era_id_upto = MAX_ACTIVE_ERAS + 5; // 45 active eras
    evict_excess_eras(
        &mut meta,
        100_000,
        0,
        &mut |_| ArchiveTokenBreakdown {
            era_tokens: 1_000,
            episode_tokens: 0,
        },
        &mut |era| Some(era * 50),
    );
    assert_eq!(meta.evicted_era_upto, ERA_EVICTION_BATCH);
    assert_eq!(meta.evicted_seq_upto, ERA_EVICTION_BATCH * 50);

    // 3. Token-cap eviction stops cleanly when era_end_seq returns None (never writes 0).
    let mut unpersisted = FrameMeta::new(FrameId(0), None);
    unpersisted.projected_era_id_upto = 12;
    evict_excess_eras(
        &mut unpersisted,
        500,
        0,
        &mut |m| ArchiveTokenBreakdown {
            era_tokens: ((m.projected_era_id_upto - m.evicted_era_upto) as u32) * 300,
            episode_tokens: 0,
        },
        &mut |era| if era <= 4 { Some(era * 20) } else { None },
    );
    // evict_count = min(12 - 4, 10) = 8 -> target_era = 8 -> era_end_seq(8) = None -> stops cleanly.
    assert_eq!(unpersisted.evicted_era_upto, 0);
    assert_eq!(unpersisted.evicted_seq_upto, 0);
}

#[test]
fn reconcile_settle_cold_resume_adopts_staged_freezes_tombstones_and_preserves_tiny_receipts() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.latest_sealed_seq = 2;
    meta.projected_sealed_seq = 0;
    meta.latest_episode_id = 1;
    meta.latest_era_id = 1;
    meta.latest_era_covered_ep = 1;
    meta.forced_stub_seqs.insert(1); // <= projected_sealed_seq after settle, should GC
    meta.forced_stub_seqs.insert(4); // > projected_sealed_seq, stays

    let mut rules = RuleBoard::default();
    assert!(rules.mutate("branch", Some("main".to_owned()), 3));

    let same_file = LineageKey::FileFullRead {
        normalized_path: "src/lib.rs".to_owned(),
    };
    let groups = vec![
        make_group(
            1,
            vec![
                make_header(1, SpanRoleKind::User, LineageKey::None, 50, 50),
                make_header(2, SpanRoleKind::Assistant, LineageKey::None, 50, 50),
            ],
        ),
        make_group(
            2,
            vec![
                // Large read -> should be tombstoned by seq 5.
                make_header(3, SpanRoleKind::ToolResult, same_file.clone(), 400, 120),
                // Tiny write receipt (<= 24 tokens) -> MUST NOT be tombstoned!
                make_header(4, SpanRoleKind::ToolResult, same_file.clone(), 10, 10),
            ],
        ),
        make_group(
            3,
            vec![make_header(
                5,
                SpanRoleKind::ToolResult,
                same_file,
                400,
                120,
            )],
        ),
    ];

    settle_cold_resume_meta(
        &mut meta,
        &rules,
        &groups,
        10_000,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
    );

    assert_eq!(meta.projected_sealed_seq, 2);
    assert_eq!(meta.projected_era_id_upto, 1);
    assert_eq!(meta.projected_era_covered_ep, 1);
    assert_eq!(meta.anchored_rule_revision, 1);
    assert_eq!(
        meta.anchored_rules_snapshot
            .get("branch")
            .map(String::as_str),
        Some("main")
    );
    assert_eq!(meta.saved_l0_start_group, TurnGroupId(4));
    assert!(!meta.forced_stub_seqs.contains(&1));
    assert!(meta.forced_stub_seqs.contains(&4));
    assert_eq!(meta.pinned_tombstones.get(&3), Some(&5));
    assert_eq!(meta.pinned_tombstones.get(&4), None);

    // Calling settle_cold_resume_meta on empty groups keeps saved_l0_start_group >= 1.
    let mut empty_meta = FrameMeta::new(FrameId(0), None);
    empty_meta.saved_l0_start_group = TurnGroupId(0);
    settle_cold_resume_meta(
        &mut empty_meta,
        &rules,
        &[],
        10_000,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
    );
    assert_eq!(empty_meta.saved_l0_start_group, TurnGroupId(1));
}

#[test]
fn reconcile_watermarks_pressure_shedding_emergency_ladder_and_seal_gating() {
    let rules = RuleBoard::default();

    // 1. Empty groups only records last_reconciled_b_hist.
    let mut meta = FrameMeta::new(FrameId(0), None);
    let empty_out = reconcile_watermarks_on_commit(
        &mut meta,
        &rules,
        &[],
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        10_000,
        &POLICY_CODING_REACT,
    );
    assert_eq!(meta.last_reconciled_b_hist, 10_000);
    assert!(empty_out.sync_fallback_episode_ranges.is_empty());
    assert_eq!(empty_out.soft_seal_ticket, None);

    // 2. Single oversized latest group forces its highest-saving spans into forced_stub_seqs.
    meta.saved_l0_start_group = TurnGroupId(0);
    let oversized_group = make_group(
        1,
        vec![
            make_header(1, SpanRoleKind::User, LineageKey::None, 100, 100),
            make_header(2, SpanRoleKind::ToolResult, LineageKey::None, 5_000, 300),
            make_header(3, SpanRoleKind::ToolResult, LineageKey::None, 4_000, 200),
        ],
    );
    let out_oversized = reconcile_watermarks_on_commit(
        &mut meta,
        &rules,
        &[oversized_group],
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        10_000, // b_l0_high = 6_000
        &POLICY_CODING_REACT,
    );
    assert_eq!(out_oversized.soft_seal_ticket, None);
    assert_eq!(meta.saved_l0_start_group, TurnGroupId(1));
    assert!(meta.forced_stub_seqs.contains(&2));
    assert!(!meta.forced_stub_seqs.contains(&3));

    // 3. Soft seal gating: 12 tiny L1 groups whose combined tokens < 400 (FALLBACK_EPISODE_ESTIMATE_TOKENS)
    //    must NOT be sealed into a larger 400-token episode!
    let mut tiny_meta = FrameMeta::new(FrameId(0), None);
    tiny_meta.saved_l0_start_group = TurnGroupId(15);
    let mut tiny_groups: Vec<TurnGroupSummary> = (1..=SOFT_SEAL_MIN_GROUPS as u64)
        .map(|g| {
            make_group(
                g,
                vec![make_header(g, SpanRoleKind::User, LineageKey::None, 20, 20)],
            )
        })
        .collect();
    tiny_groups.push(make_group(
        15,
        vec![make_header(
            15,
            SpanRoleKind::User,
            LineageKey::None,
            100,
            100,
        )],
    ));
    let tiny_out = reconcile_watermarks_on_commit(
        &mut tiny_meta,
        &rules,
        &tiny_groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        50_000,
        &POLICY_CODING_REACT,
    );
    assert_eq!(
        tiny_out.soft_seal_ticket, None,
        "must refuse to seal tiny L1 stubs into a larger episode"
    );

    // 4. Soft seal batch capping at SOFT_SEAL_MAX_GROUPS (24) and SOFT_SEAL_MAX_TOKENS (12,000).
    let mut big_l1_meta = FrameMeta::new(FrameId(0), None);
    big_l1_meta.saved_l0_start_group = TurnGroupId(30);
    let mut many_groups: Vec<TurnGroupSummary> = (1..=28)
        .map(|g| {
            make_group(
                g,
                vec![make_header(
                    g,
                    SpanRoleKind::User,
                    LineageKey::None,
                    100,
                    100,
                )],
            )
        })
        .collect();
    many_groups.push(make_group(
        30,
        vec![make_header(
            30,
            SpanRoleKind::User,
            LineageKey::None,
            50,
            50,
        )],
    ));
    let capped_groups_out = reconcile_watermarks_on_commit(
        &mut big_l1_meta,
        &rules,
        &many_groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        100_000,
        &POLICY_CODING_REACT,
    );
    assert_eq!(
        capped_groups_out.soft_seal_ticket,
        Some(SoftSealTicket {
            expected_prev_sealed_seq: 0,
            seal_seq_range: (1, SOFT_SEAL_MAX_GROUPS as u64),
        })
    );

    let mut tok_cap_meta = FrameMeta::new(FrameId(0), None);
    tok_cap_meta.saved_l0_start_group = TurnGroupId(10);
    let mut heavy_l1: Vec<TurnGroupSummary> = (1..=5)
        .map(|g| {
            make_group(
                g,
                vec![make_header(
                    g,
                    SpanRoleKind::User,
                    LineageKey::None,
                    5_000,
                    5_000,
                )],
            )
        })
        .collect();
    heavy_l1.push(make_group(
        10,
        vec![make_header(
            10,
            SpanRoleKind::User,
            LineageKey::None,
            50,
            50,
        )],
    ));
    let tok_cap_out = reconcile_watermarks_on_commit(
        &mut tok_cap_meta,
        &rules,
        &heavy_l1,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        100_000, // b_l1_cap = 25_000, soft_limit = 16_250; 25_000 >= 16_250 triggers soft seal
        &POLICY_CODING_REACT,
    );
    assert_eq!(
        tok_cap_out.soft_seal_ticket,
        Some(SoftSealTicket {
            expected_prev_sealed_seq: 0,
            seal_seq_range: (1, 2), // 2 * 5000 = 10_000 <= SOFT_SEAL_MAX_TOKENS (12_000); 3rd would exceed
        })
    );
    assert_eq!(SOFT_SEAL_MAX_TOKENS, 12_000);

    // 5. Hard watermark (85%) emergency ladder:
    //    - Triggers sync fallback era rollup when >= 16 unrolled episodes & archive > cap.
    //    - Triggers sync fallback episode seal for old groups.
    //    - Triggers forced_stub_seqs AND forced_micro_stub_seqs on the latest group when still > b_hist.
    let mut emerg_meta = FrameMeta::new(FrameId(0), None);
    emerg_meta.latest_episode_id = ERA_ROLLUP_BATCH_SIZE * 2; // 32 episodes ready
    emerg_meta.latest_era_covered_ep = 0;
    emerg_meta.latest_sealed_seq = 100;
    emerg_meta.projected_sealed_seq = 100;
    emerg_meta.saved_l0_start_group = TurnGroupId(10);

    let emerg_groups = vec![
        make_group(
            10,
            vec![make_header(
                101,
                SpanRoleKind::ToolResult,
                LineageKey::None,
                3_000,
                1_500,
            )],
        ),
        make_group(
            11,
            vec![make_header(
                102,
                SpanRoleKind::ToolResult,
                LineageKey::None,
                3_000,
                1_500,
            )],
        ),
        make_group(
            12,
            vec![
                make_header(103, SpanRoleKind::User, LineageKey::None, 2_000, 1_000),
                make_header(
                    104,
                    SpanRoleKind::ToolResult,
                    LineageKey::None,
                    4_000,
                    3_500,
                ),
            ],
        ),
    ];

    let emerg_out = reconcile_watermarks_on_commit(
        &mut emerg_meta,
        &rules,
        &emerg_groups,
        |m| {
            let unrolled_eps = m
                .latest_episode_id
                .saturating_sub(m.projected_era_covered_ep);
            ArchiveTokenBreakdown {
                era_tokens: (m.projected_era_id_upto as u32) * 480,
                episode_tokens: (unrolled_eps as u32) * 200,
            }
        },
        |era_id| Some(era_id * 50),
        5_000, // b_hard = 4_250, b_archive_cap = 750
        &POLICY_CODING_REACT,
    );

    assert_eq!(emerg_out.sync_fallback_era_ranges, vec![(1, 16), (17, 32)]);
    assert_eq!(emerg_out.sync_fallback_episode_ranges, vec![(101, 102)]);
    assert_eq!(emerg_meta.latest_era_id, 2);
    assert_eq!(emerg_meta.projected_era_id_upto, 2);
    assert_eq!(emerg_meta.latest_episode_id, 33);
    assert_eq!(emerg_meta.projected_sealed_seq, 102);
    assert!(emerg_meta.forced_stub_seqs.contains(&103));
    assert!(emerg_meta.forced_micro_stub_seqs.contains(&104));

    // 6. When unrolled episodes >= 16 and not consumed by emergency ladder, emits era_rollup_ticket.
    let mut ticket_meta = FrameMeta::new(FrameId(0), None);
    ticket_meta.latest_episode_id = ERA_ROLLUP_BATCH_SIZE;
    let ticket_out = reconcile_watermarks_on_commit(
        &mut ticket_meta,
        &rules,
        &[make_group(
            1,
            vec![make_header(1, SpanRoleKind::User, LineageKey::None, 50, 50)],
        )],
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        50_000,
        &POLICY_CODING_REACT,
    );
    assert_eq!(
        ticket_out.era_rollup_ticket,
        Some(EraRollupTicket {
            expected_prev_era_covered_ep: 0,
            episode_range: (1, ERA_ROLLUP_BATCH_SIZE),
        })
    );

    // 7. Hard watermark refuses to sync-seal tiny L1 groups (removed <= 400) when total <= b_hist.
    let mut no_tiny_seal_meta = FrameMeta::new(FrameId(0), None);
    no_tiny_seal_meta.saved_l0_start_group = TurnGroupId(2);
    let no_tiny_seal_groups = vec![
        make_group(
            1,
            vec![make_header(
                1,
                SpanRoleKind::User,
                LineageKey::None,
                100,
                100,
            )],
        ),
        make_group(
            2,
            vec![make_header(
                2,
                SpanRoleKind::User,
                LineageKey::None,
                100,
                100,
            )],
        ),
    ];
    let no_tiny_out = reconcile_watermarks_on_commit(
        &mut no_tiny_seal_meta,
        &rules,
        &no_tiny_seal_groups,
        |_| ArchiveTokenBreakdown {
            era_tokens: 4_100,
            episode_tokens: 0,
        }, // compiled = 4_300 > b_hard (4_250) and <= b_hist (5_000), removed = 100 <= 400
        |_| None,
        5_000,
        &POLICY_CODING_REACT,
    );
    assert!(no_tiny_out.sync_fallback_episode_ranges.is_empty());
    assert_eq!(FALLBACK_EPISODE_ESTIMATE_TOKENS, 400);
}

// ===========================================================================
// 4. context_compiler.rs — 4-layer view, modes, signatures, pairing, breakpoints
// ===========================================================================

#[test]
fn context_compiler_query_bounds_and_four_layer_view_invariants() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.evicted_era_upto = 2;
    meta.evicted_seq_upto = 120;
    meta.projected_era_id_upto = 3;
    meta.projected_era_covered_ep = 48;
    meta.projected_sealed_seq = 200;
    meta.latest_era_id = 4;
    meta.latest_era_covered_ep = 64;
    meta.latest_sealed_seq = 240;
    meta.saved_l0_start_group = TurnGroupId(3);
    meta.anchored_rules_snapshot
        .insert("anchored_rule".to_owned(), "v1".to_owned());
    meta.pinned_tombstones.insert(202, 206);
    meta.forced_micro_stub_seqs.insert(203);
    meta.forced_stub_seqs.insert(207); // Forced L1 inside current turn (after last user)!

    assert_eq!(
        select_query_bounds(&meta, CompileMode::Normal),
        LedgerQueryBounds {
            era_id_gt: 2,
            era_id_lte: 3,
            episode_id_gt: 48,
            episode_end_seq_lte: 200,
            active_span_seq_gt: 200,
        }
    );
    assert_eq!(
        select_query_bounds(&meta, CompileMode::ColdHandoff),
        LedgerQueryBounds {
            era_id_gt: 2,
            era_id_lte: 4,
            episode_id_gt: 64,
            episode_end_seq_lte: 240,
            active_span_seq_gt: 240,
        }
    );

    // Live board has an unanchored rule that must stay invisible in Normal mode
    // and appear only in ColdHandoff.
    let mut live_board = RuleBoard::default();
    assert!(live_board.mutate("live_only_rule", Some("v2".to_owned()), 205));

    let eras = vec![EraBlock {
        era_id: 3,
        frame_id: FrameId(0),
        covered_episode_range: (33, 48),
        covered_seq_range: (121, 180),
        macro_summary: "era three summary".to_owned(),
        global_milestones: vec!["M1".to_owned()],
        anchor_terms: vec!["era3".to_owned()],
        token_cost: 80,
        origin: ArchiveOrigin::AsyncModelSummary,
    }];
    let episodes = vec![EpisodeBlock {
        episode_id: 49,
        frame_id: FrameId(0),
        covered_seq_range: (181, 200),
        objective_narrative: "episode forty-nine narrative".to_owned(),
        pinned_decisions: vec!["D1".to_owned(), "D2".to_owned()],
        rejected_alternatives: Vec::new(),
        touched_files_and_symbols: Vec::new(),
        unresolved_threads: vec!["Open1".to_owned()],
        anchor_terms: Vec::new(),
        token_cost: 60,
        origin: ArchiveOrigin::AsyncModelSummary,
    }];

    // Group 2 (L1 zone): User with image (dropped in L1), old Assistant with reasoning (dropped in L1),
    // Tombstoned ToolResult, MicroReceipt ToolResult.
    let mut g2_user = make_span(201, 2, SpanRole::User, "old user prompt");
    g2_user.images = vec![json!({"url": "data:image/png;base64,AA=="})];
    let mut g2_tomb = make_span(
        202,
        2,
        SpanRole::ToolResult {
            tool_call_id: "call_old".to_owned(),
            tool_name: "read_file".to_owned(),
            is_error: false,
        },
        "old file content",
    );
    g2_tomb.content_bytes = Some(16);
    let mut g2_micro = make_span(
        203,
        2,
        SpanRole::ToolResult {
            tool_call_id: "call_big".to_owned(),
            tool_name: "run_command".to_owned(),
            is_error: true,
        },
        "ignored because content_bytes overrides",
    );
    g2_micro.content_bytes = Some(99_999);
    let mut g2_old_asst = make_span(204, 2, SpanRole::Assistant, "old assistant answer");
    g2_old_asst.reasoning_blocks = vec![ReasoningBlock {
        text: Some("old thought".to_owned()),
        signature: Some("old_sig".to_owned()),
        redacted_data: None,
        provider_hint: None,
    }];
    let g2_sub = make_span(
        205,
        2,
        SpanRole::SubFrameReceipt {
            child_frame: FrameId(4),
        },
        "subframe summary",
    );

    // Group 3 (L0 zone): Current User with passive recall + media,
    // Assistant forced into L1Stub AFTER last user (MUST preserve reasoning signature + pair tool_call_id!),
    // matching ToolResult in L0.
    let mut g3_user = make_span(206, 3, SpanRole::User, "current user request");
    g3_user.images = vec![json!({"id": "img-1"})];
    g3_user.videos = vec![json!({"id": "vid-1"})];
    g3_user.l0_recalled_attachment =
        Some("<recalled_archive_evidence>hit</recalled_archive_evidence>".to_owned());

    let sig_block = ReasoningBlock {
        text: Some("current turn thinking".to_owned()),
        signature: Some("anthropic_sig_must_survive".to_owned()),
        redacted_data: None,
        provider_hint: Some("anthropic".to_owned()),
    };
    let mut g3_asst = make_span(207, 3, SpanRole::Assistant, "raw assistant");
    g3_asst.l1_stub_text = "stubbed assistant".to_owned();
    g3_asst.reasoning_blocks = vec![sig_block.clone()];
    g3_asst.tool_calls = vec![ToolCallSpec {
        id: "call_live_1".to_owned(),
        name: "read_file".to_owned(),
        arguments_json: r#"{"path":"src/lib.rs","raw":true}"#.to_owned(),
        arguments_l1_json: r#"{"path":"src/lib.rs"}"#.to_owned(),
    }];

    let g3_tool = make_span(
        208,
        3,
        SpanRole::ToolResult {
            tool_call_id: "call_live_1".to_owned(),
            tool_name: "read_file".to_owned(),
            is_error: false,
        },
        "fn main() {}",
    );

    let spans = vec![
        g2_user,
        g2_tomb,
        g2_micro,
        g2_old_asst,
        g2_sub,
        g3_user,
        g3_asst,
        g3_tool,
    ];

    let normal_view = compile_view_readonly(
        "SYS PROMPT",
        CompileMode::Normal,
        &meta,
        &live_board,
        &eras,
        &episodes,
        &spans,
    );

    // 4 cache breakpoints: System, Archive, last L1 span (seq=205), last message (seq=208).
    assert_eq!(normal_view.cache_breakpoint_count(), 4);

    // Layer 1: System.
    assert_eq!(
        normal_view.messages[0],
        WireMessage::System {
            content: "SYS PROMPT".to_owned(),
            cache_breakpoint: true,
        }
    );

    // Layer 2: Archive with ColdArchive + Era + Episode + Decisions + Open.
    match &normal_view.messages[1] {
        WireMessage::User {
            content,
            is_meta,
            cache_breakpoint,
            ..
        } => {
            assert!(*is_meta);
            assert!(*cache_breakpoint);
            assert!(content.contains("[ColdArchive eras=1..=2 | seq=1..=120"));
            assert!(content.contains("[Era #3 | ep=33..=48 | seq=121..=180] era three summary"));
            assert!(content.contains("[Episode #49 | seq=181..=200] episode forty-nine narrative"));
            assert!(content.contains("  Decisions: D1 | D2\n"));
            assert!(content.contains("  Open: Open1\n"));
        }
        other => panic!("expected archive meta user message, got {other:?}"),
    }

    // Layer 3: Anchored rules only (NOT live_only_rule).
    match &normal_view.messages[2] {
        WireMessage::User {
            content,
            is_meta,
            cache_breakpoint,
            ..
        } => {
            assert!(*is_meta);
            assert!(!*cache_breakpoint);
            assert!(content.contains("- anchored_rule = v1\n"));
            assert!(!content.contains("live_only_rule"));
        }
        other => panic!("expected rules meta user message, got {other:?}"),
    }

    // Layer 4 checks:
    // seq 201 (L1 User): images stripped.
    match &normal_view.messages[3] {
        WireMessage::User { images, videos, .. } => {
            assert!(images.is_empty());
            assert!(videos.is_empty());
        }
        other => panic!("expected L1 user, got {other:?}"),
    }
    // seq 202 (Tombstone): SupersededReceipt pointing to 206.
    match &normal_view.messages[4] {
        WireMessage::ToolResult {
            tool_call_id,
            content,
            ..
        } => {
            assert_eq!(tool_call_id, "call_old");
            assert_eq!(
                content,
                "[SupersededReceipt seq=202: identical resource re-read/updated at seq=206]"
            );
        }
        other => panic!("expected tombstone tool result, got {other:?}"),
    }
    // seq 203 (MicroReceipt): uses content_bytes=99_999.
    match &normal_view.messages[5] {
        WireMessage::ToolResult {
            tool_call_id,
            content,
            is_error,
            ..
        } => {
            assert_eq!(tool_call_id, "call_big");
            assert!(*is_error);
            assert_eq!(
                content,
                "[MicroReceipt seq=203 bytes=99999 -- call recall_span(seq_start=203, seq_end=203)]"
            );
        }
        other => panic!("expected micro receipt tool result, got {other:?}"),
    }
    // seq 204 (old L1 Assistant): reasoning_blocks stripped.
    match &normal_view.messages[6] {
        WireMessage::Assistant {
            reasoning_blocks, ..
        } => {
            assert!(reasoning_blocks.is_empty());
        }
        other => panic!("expected old L1 assistant, got {other:?}"),
    }
    // seq 205 (last L1 span = SubFrameReceipt): carries breakpoint 3.
    match &normal_view.messages[7] {
        WireMessage::User {
            content,
            is_meta,
            cache_breakpoint,
            ..
        } => {
            assert!(*is_meta);
            assert!(*cache_breakpoint);
            assert_eq!(content, "[SubFrameReceipt child_frame=4] subframe summary");
        }
        other => panic!("expected subframe receipt, got {other:?}"),
    }
    // seq 206 (L0 User): keeps images, videos, and passive recall attachment.
    match &normal_view.messages[8] {
        WireMessage::User {
            content,
            images,
            videos,
            ..
        } => {
            assert!(content.contains("current user request"));
            assert!(content.contains("<recalled_archive_evidence>hit</recalled_archive_evidence>"));
            assert_eq!(images.len(), 1);
            assert_eq!(videos.len(), 1);
        }
        other => panic!("expected L0 user, got {other:?}"),
    }
    // seq 207 (forced-L1 Assistant in current turn after last User):
    // MUST preserve reasoning_blocks signature for Anthropic/Gemini tool continuation,
    // use L1 tool args, and keep tool_call id paired with seq 208!
    match &normal_view.messages[9] {
        WireMessage::Assistant {
            reasoning_blocks,
            content,
            tool_calls,
            ..
        } => {
            assert_eq!(reasoning_blocks, &[sig_block]);
            assert_eq!(content, "stubbed assistant");
            assert_eq!(
                tool_calls,
                &[WireToolCall {
                    id: "call_live_1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments_json: r#"{"path":"src/lib.rs"}"#.to_owned(),
                }]
            );
        }
        other => panic!("expected current-turn forced-L1 assistant, got {other:?}"),
    }
    // seq 208 (paired ToolResult): carries final breakpoint 4.
    match &normal_view.messages[10] {
        WireMessage::ToolResult {
            tool_call_id,
            content,
            cache_breakpoint,
            ..
        } => {
            assert_eq!(tool_call_id, "call_live_1");
            assert_eq!(content, "fn main() {}");
            assert!(*cache_breakpoint);
        }
        other => panic!("expected paired tool result, got {other:?}"),
    }

    // ColdHandoff mode: uses live RuleBoard, drops media/attachments/reasoning on L0 spans,
    // and omits the L1-end breakpoint (3 breakpoints: System, Archive, final message).
    let cold_view = compile_view_readonly(
        "SYS PROMPT",
        CompileMode::ColdHandoff,
        &meta,
        &live_board,
        &eras,
        &episodes,
        &spans,
    );
    assert_eq!(cold_view.cache_breakpoint_count(), 3);
    match &cold_view.messages[2] {
        WireMessage::User { content, .. } => {
            assert!(content.contains("- live_only_rule = v2\n"));
            assert!(!content.contains("anchored_rule"));
        }
        other => panic!("expected live rules in ColdHandoff, got {other:?}"),
    }
    match &cold_view.messages[8] {
        WireMessage::User {
            content,
            images,
            videos,
            ..
        } => {
            assert!(!content.contains("<recalled_archive_evidence>"));
            assert!(images.is_empty());
            assert!(videos.is_empty());
        }
        other => panic!("expected degraded user in ColdHandoff, got {other:?}"),
    }
    match &cold_view.messages[9] {
        WireMessage::Assistant {
            reasoning_blocks, ..
        } => {
            assert!(reasoning_blocks.is_empty());
        }
        other => {
            panic!("expected degraded assistant without reasoning in ColdHandoff, got {other:?}")
        }
    }
}

// ===========================================================================
// 5. fallback_seal.rs — deterministic episode & era synthesis
// ===========================================================================

fn failed_run(seq: SeqNo, output: &str) -> SpanRecord {
    make_span(
        seq,
        seq,
        SpanRole::ToolResult {
            tool_call_id: format!("attempt-{seq}"),
            tool_name: "run_command".into(),
            is_error: true,
        },
        output,
    )
}

#[test]
fn fallback_seal_keeps_diagnostics_and_distinct_conclusions_after_retries() {
    let log = |outcome: &str| {
        format!(
            "{}\nerror[E0425]: unknown metric\n{}\nraw-only-middle\n{}\n{outcome}\nFAILED\n[exit code: 1]",
            "starting ".repeat(100),
            "collecting observations\n".repeat(30),
            "采样结束，等待结果\n".repeat(40),
        )
    };
    let first = log("结果: group A");
    let mut spans: Vec<_> = (1..=9).map(|seq| failed_run(seq, &first)).collect();
    spans.push(failed_run(10, &log("结果: group B")));
    assert!(spans[0].l1_stub_text.contains("--- DIAGNOSTICS ---"));
    assert!(!spans[0].l1_stub_text.contains("raw-only-middle"));
    let episode = synthesize_deterministic_episode(1, FrameId(0), (1, 10), &spans);
    let threads = &episode.unresolved_threads;
    assert_eq!(threads.len(), 2, "{threads:?}");
    for (thread, seq, conclusion) in [(&threads[0], 1, "group A"), (&threads[1], 10, "group B")] {
        let excerpt = thread
            .strip_prefix(&format!("[seq={seq} tool_err:run_command] "))
            .unwrap();
        assert!(excerpt.len() <= 220);
        assert!(excerpt.contains("error[E0425]"), "{excerpt}");
        assert!(excerpt.contains(conclusion), "{excerpt}");
        assert!(!excerpt.contains("raw-only-middle"));
        assert!(!excerpt.contains("ToolReceipt") && !excerpt.contains("recall_span"));
    }
}

#[test]
fn fallback_seal_keeps_utf8_error_tails_without_diagnostic_keywords() {
    for prefix in ["", "a\nb\nc\n", &"progress\n".repeat(30)] {
        let output = format!("{prefix}{}结论甲", "观测".repeat(300));
        let span = failed_run(1, &output);
        assert!(span.l1_stub_text.contains("结论甲"), "prefix={prefix:?}");
        let episode = synthesize_deterministic_episode(1, FrameId(0), (1, 1), &[span]);
        let thread = &episode.unresolved_threads[0];
        assert!(thread.ends_with("结论甲"), "{thread}");
        assert!(thread.len() <= "[seq=1 tool_err:run_command] ".len() + 220);
    }
}

#[test]
fn fallback_seal_retains_line_bounds_and_does_not_recover_omitted_text() {
    let output = format!(
        "{}hidden-head{}\n{}hidden-tail{}结论\n[exit code: 1]",
        "a".repeat(300),
        "b".repeat(400),
        "c".repeat(400),
        "d".repeat(300),
    );
    let span = failed_run(1, &output);
    assert!(!span.l1_stub_text.contains("hidden-"));
    let episode = synthesize_deterministic_episode(1, FrameId(0), (1, 1), &[span]);
    let thread = &episode.unresolved_threads[0];
    assert!(!thread.contains("hidden-"));
    assert!(thread.ends_with("结论 [exit code: 1]"));
}

#[test]
fn fallback_seal_distinguishes_short_l1_results_with_the_same_long_prefix() {
    let prefix = "same prefix ".repeat(30);
    let spans = [
        failed_run(1, &format!("{prefix}model A")),
        failed_run(2, &format!("{prefix}model a")),
        failed_run(3, &format!("{prefix}model A")),
    ];
    assert!(spans[0].l1_stub_text.len() <= TOOL_RESULT_STUB_THRESHOLD_BYTES);
    let episode = synthesize_deterministic_episode(1, FrameId(0), (1, 3), &spans);
    assert_eq!(episode.unresolved_threads.len(), 2);
    assert!(episode.unresolved_threads[0].ends_with("model A"));
    assert!(episode.unresolved_threads[1].ends_with("model a"));
}

#[test]
fn fallback_seal_extracts_anchors_files_errors_and_enforces_bounds() {
    // 1. Empty narrative fallback when no user/assistant/subframe text or calls exist.
    let ok_tool = make_span(
        1,
        1,
        SpanRole::ToolResult {
            tool_call_id: "c1".to_owned(),
            tool_name: "check_status".to_owned(),
            is_error: false,
        },
        "scanned src/main.rs with helper_symbol_name",
    );
    let fallback_ep = synthesize_deterministic_episode(1, FrameId(0), (1, 1), &[ok_tool]);
    assert_eq!(
        fallback_ep.objective_narrative,
        "Archived execution spans [seq=1..=1]; invoke recall_span for verbatim inspection."
    );
    assert!(fallback_ep
        .touched_files_and_symbols
        .contains(&"src/main.rs".to_owned()));
    assert!(fallback_ep
        .anchor_terms
        .contains(&"helper_symbol_name".to_owned()));

    // 2. Mixed roles: user, assistant prose+tools, assistant prose-only, subframe receipt,
    //    bare/non-JSON tool call, >8 failed tool results, and >3200B total text.
    let mut spans = Vec::new();
    spans.push(make_span(
        1,
        1,
        SpanRole::User,
        "Fix compile_view_readonly in packages/tofu-compaction/src/lib.rs",
    ));
    let mut asst_both = make_span(
        2,
        1,
        SpanRole::Assistant,
        "Inspecting file and running query",
    );
    asst_both.tool_calls = vec![
        ToolCallSpec {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments_json: r#"{"file_path":"docs/TESTING_STRATEGY.md"}"#.to_owned(),
            arguments_l1_json: r#"{"file_path":"docs/TESTING_STRATEGY.md"}"#.to_owned(),
        },
        ToolCallSpec {
            id: "c2".to_owned(),
            name: "search_web".to_owned(),
            arguments_json: r#"{"query":"rust btreemap"}"#.to_owned(),
            arguments_l1_json: r#"{"query":"rust btreemap"}"#.to_owned(),
        },
        ToolCallSpec {
            id: "c3".to_owned(),
            name: "bare_tool".to_owned(),
            arguments_json: "not-json".to_owned(),
            arguments_l1_json: "not-json".to_owned(),
        },
    ];
    spans.push(asst_both);
    spans.push(make_span(3, 1, SpanRole::Assistant, "Prose only step"));
    spans.push(make_span(
        4,
        1,
        SpanRole::SubFrameReceipt {
            child_frame: FrameId(2),
        },
        "Subframe updated Cargo.toml and Makefile.sh",
    ));

    // Add 10 error tool results (capped at 8 unresolved_threads) plus lots of user spans to test 3200B bound.
    for i in 0..10u64 {
        spans.push(make_span(
            5 + i,
            2,
            SpanRole::ToolResult {
                tool_call_id: format!("err_{i}"),
                tool_name: "run_command".to_owned(),
                is_error: true,
            },
            &format!("error number {i} in module_err_{i}.rs"),
        ));
    }
    for i in 0..30u64 {
        spans.push(make_span(
            20 + i,
            3,
            SpanRole::User,
            &format!("long prompt segment {i:02} {}", "word ".repeat(40)),
        ));
    }

    let ep = synthesize_deterministic_episode(5, FrameId(0), (1, 49), &spans);
    assert_eq!(ep.episode_id, 5);
    assert_eq!(ep.origin, ArchiveOrigin::DeterministicFallback);
    assert!(ep.objective_narrative.contains("[seq=1 user]"));
    assert!(ep
        .objective_narrative
        .contains("[seq=2 assistant] Inspecting file and running query -> [read_file(docs/TESTING_STRATEGY.md), search_web(rust btreemap), bare_tool]"));
    assert!(ep
        .objective_narrative
        .contains("[seq=3 assistant] Prose only step"));
    assert!(ep.objective_narrative.len() <= 3200);
    assert_eq!(ep.unresolved_threads.len(), 8);
    assert!(ep.touched_files_and_symbols.len() <= 32);
    assert!(ep.anchor_terms.len() <= 40);

    // 3. Era synthesis with empty input and with massive episodes exceeding milestone/anchor/summary bounds.
    let empty_era = synthesize_deterministic_era(1, FrameId(0), (1, 1), &[]);
    assert_eq!(empty_era.covered_seq_range, (0, 0));
    assert!(empty_era.macro_summary.is_empty());

    let huge_episodes: Vec<EpisodeBlock> = (1..=30)
        .map(|id| EpisodeBlock {
            episode_id: id,
            frame_id: FrameId(0),
            covered_seq_range: (id * 10, id * 10 + 9),
            objective_narrative: format!("Episode {id} {}", "narrative ".repeat(30)),
            pinned_decisions: vec![format!("Decision {id}a"), format!("Decision {id}b")],
            rejected_alternatives: Vec::new(),
            touched_files_and_symbols: Vec::new(),
            unresolved_threads: Vec::new(),
            anchor_terms: vec![format!("ANCHOR_{id}_A"), format!("anchor_{id}_b")],
            token_cost: 200,
            origin: ArchiveOrigin::AsyncModelSummary,
        })
        .collect();
    let era = synthesize_deterministic_era(2, FrameId(0), (1, 30), &huge_episodes);
    assert_eq!(era.era_id, 2);
    assert_eq!(era.covered_episode_range, (1, 30));
    assert_eq!(era.covered_seq_range, (10, 309));
    assert!(era.macro_summary.len() <= 3600);
    assert_eq!(era.global_milestones.len(), 24);
    assert_eq!(era.anchor_terms.len(), 48);
    assert_eq!(era.origin, ArchiveOrigin::DeterministicFallback);
}

// ===========================================================================
// 6. ops.rs — parsing, all 8 LedgerOps, bridges, slimming, reset, faults
// ===========================================================================

#[test]
fn ops_parse_validation_matrix_all_operations_and_error_classifications() {
    // Unknown operation -> Ok(None).
    let unknown =
        parse("turn.unknown.op", &Map::new(), AUTH_OWNER).expect("unknown op is Ok(None)");
    assert!(unknown.is_none());

    // Owner validation: missing, zero, mismatch, bad conversation_id, bad frame_id.
    let err_missing = parse("turn.ledger.compile_view", &Map::new(), AUTH_OWNER).unwrap_err();
    assert_eq!(err_missing.kind(), io::ErrorKind::InvalidInput);

    let err_zero = parse(
        "turn.ledger.compile_view",
        &payload_map(json!({"user_id": 0, "conversation_id": CONV_ID})),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_zero.kind(), io::ErrorKind::InvalidInput);

    let err_mismatch = parse(
        "turn.ledger.compile_view",
        &payload_map(json!({"owner_user_id": AUTH_OWNER + 1, "conversation_id": CONV_ID})),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_mismatch.kind(), io::ErrorKind::PermissionDenied);

    let err_empty_conv = parse(
        "turn.ledger.compile_view",
        &payload_map(json!({"user_id": AUTH_OWNER, "conversation_id": ""})),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_empty_conv.kind(), io::ErrorKind::InvalidInput);

    let err_long_conv = conversation_prefix(&"c".repeat(257)).unwrap_err();
    assert_eq!(err_long_conv.kind(), io::ErrorKind::InvalidInput);
    let err_empty_prefix = conversation_prefix("").unwrap_err();
    assert_eq!(err_empty_prefix.kind(), io::ErrorKind::InvalidInput);

    let err_bad_frame = parse(
        "turn.ledger.compile_view",
        &payload_map(json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "frame_id": "bad"})),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_bad_frame.kind(), io::ErrorKind::InvalidInput);

    // compile_view mode & system_prompt validation.
    let err_mode = parse(
        "turn.ledger.compile_view",
        &payload_map(json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "mode": "bogus"})),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_mode.kind(), io::ErrorKind::InvalidInput);

    let err_sys_type = parse(
        "turn.ledger.compile_view",
        &payload_map(
            json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "system_prompt": 123}),
        ),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_sys_type.kind(), io::ErrorKind::InvalidInput);

    let err_sys_big = parse(
        "turn.ledger.compile_view",
        &payload_map(json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "system_prompt": "s".repeat(1024 * 1024 + 1)
        })),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_sys_big.kind(), io::ErrorKind::InvalidInput);

    // append_group: policy variants, model_context_limit computation, and invalid inputs.
    for pol in [
        "ordinary_chat",
        "coding_react",
        "autopilot_workflow",
        "subagent_swarm",
    ] {
        let parsed = parse(
            "turn.ledger.append_group",
            &payload_map(json!({
                "owner_user_id": AUTH_OWNER,
                "conversation_id": CONV_ID,
                "model_context_limit": 128_000,
                "fixed_overhead_tokens": 4_000,
                "max_output_tokens": 8_000,
                "policy": pol,
                "spans": [{"role": "user", "content_text": "hi"}]
            })),
            AUTH_OWNER,
        )
        .expect("valid append_group")
        .expect("recognized");
        assert!(matches!(parsed, LedgerOp::AppendGroup(_)));
    }

    let bad_append_cases = vec![
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 0, "spans": [{"role": "user"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "spans": [{"role": "user"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "policy": "unknown", "spans": [{"role": "user"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": []}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": ["not_obj"]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "alien"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "subframe_receipt"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "user", "images": "bad"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "user", "videos": 123}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "reasoning_blocks": "bad"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "reasoning_blocks": [1]}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "tool_calls": "bad"}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "tool_calls": [1]}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "tool_calls": [{"id": "", "name": "f"}]}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "tool_calls": [{"id": "1", "name": "f", "arguments_json": 9}]}]}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000, "spans": [{"role": "tool_result", "tool_arguments_json": 5}]}),
    ];
    for case in bad_append_cases {
        let err = parse("turn.ledger.append_group", &payload_map(case), AUTH_OWNER).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // Reasoning blocks > 64 and tool_calls > 128 rejected.
    let too_many_reasoning = vec![json!({"text": "t"}); 65];
    let err_r = parse(
        "turn.ledger.append_group",
        &payload_map(json!({
            "user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000,
            "spans": [{"role": "assistant", "reasoning_blocks": too_many_reasoning}]
        })),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_r.kind(), io::ErrorKind::InvalidInput);

    let too_many_calls = vec![json!({"id": "c", "name": "n"}); 129];
    let err_tc = parse(
        "turn.ledger.append_group",
        &payload_map(json!({
            "user_id": AUTH_OWNER, "conversation_id": CONV_ID, "b_hist_tokens": 8000,
            "spans": [{"role": "assistant", "tool_calls": too_many_calls}]
        })),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_tc.kind(), io::ErrorKind::InvalidInput);

    // load_slice unknown kind rejected.
    let err_slice = parse(
        "turn.compaction.load_slice",
        &payload_map(json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "kind": "invalid"})),
        AUTH_OWNER,
    )
    .unwrap_err();
    assert_eq!(err_slice.kind(), io::ErrorKind::InvalidInput);

    // seal_episode & seal_era invalid ranges and missing payloads.
    for bad in [
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_sealed_seq": 0, "covered_seq_range": [0, 5], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_sealed_seq": 0, "covered_seq_range": [5, 2], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_sealed_seq": 0, "covered_seq_range": [1], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_sealed_seq": 0, "covered_seq_start": 1, "covered_seq_end": 2, "b_hist_tokens": 8000}),
    ] {
        let err = parse(
            "turn.compaction.seal_episode",
            &payload_map(bad),
            AUTH_OWNER,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    for bad in [
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_era_covered_ep": 0, "covered_episode_range": [0, 1], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_era_covered_ep": 0, "covered_episode_range": [4, 2], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "expected_prev_era_covered_ep": 0, "covered_episode_start": 1, "covered_episode_end": 2, "b_hist_tokens": 8000}),
    ] {
        let err = parse("turn.compaction.seal_era", &payload_map(bad), AUTH_OWNER).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // rule_board.mutate validation: invalid op, uppercase key, empty set value.
    for bad in [
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "op": "drop", "key": "k"}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "op": "set", "key": "BadKey", "value": "v"}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "op": "set", "key": "good_key", "value": "   "}),
    ] {
        let err = parse("turn.rule_board.mutate", &payload_map(bad), AUTH_OWNER).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // frame.fold validation: invalid op, fold missing child_frame_id.
    for bad in [
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "op": "bogus", "b_hist_tokens": 8000}),
        json!({"user_id": AUTH_OWNER, "conversation_id": CONV_ID, "op": "fold", "b_hist_tokens": 8000}),
    ] {
        let err = parse("turn.frame.fold", &payload_map(bad), AUTH_OWNER).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn ops_tokenize_passive_recall_lineage_tombstones_and_inline_preview_reads() {
    // 1. Tokenizer: filters English + Chinese stopwords, balances ASCII and CJK bigrams up to 24.
    let mixed = format!(
        "the and for that with {} 数据库架构设计优化策略实现细节测试验证可以没有已经",
        (0..20)
            .map(|i| format!("ident_tok_{i:02}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let tokens = tokenize(&mixed);
    assert!(tokens.len() <= 24);
    assert!(!tokens.contains(&"the".to_owned()));
    assert!(!tokens.contains(&"可以".to_owned()));
    assert!(tokens.iter().any(|t| t.starts_with("ident_tok_")));
    assert!(tokens.contains(&"数据".to_owned()));
    assert!(term_prefix(CONV_ID, FrameId(0), "数据")
        .expect("term prefix")
        .contains("数据"));

    // 2. Append groups, sweep group 1 into L1, verify:
    //    - Wrong explicit turn_group_id is rejected.
    //    - Repeated read_file of same file freezes a tombstone on sweep.
    //    - Later User message sharing ASCII + CJK terms triggers passive recall attachment.
    //    - CompileView reads ZERO SPAN_NAMESPACE blobs for L1/Tombstone spans with inline preview!
    let mut store = MemoryLedgerStore::new("tenant-1");

    let bad_gid = parse_op(
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "turn_group_id": 99,
            "created_at_ms": 1000,
            "b_hist_tokens": 6_000,
            "spans": [{"role": "user", "content_text": "bad group id"}]
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(bad_gid.kind(), io::ErrorKind::InvalidInput);

    // Group 1: user + assistant calling read_file + oversized tool_result for src/app.rs (with unique term).
    let g1 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "turn_group_id": 1,
            "created_at_ms": 1001,
            "b_hist_tokens": 6_000,
            "policy": "coding_react",
            "spans": [
                {"role": "user", "content_text": "Check quantum_flux_capacitor 数据库索引"},
                {
                    "role": "assistant",
                    "content_text": "Reading src/app.rs",
                    "tool_calls": [{
                        "id": "call_r1",
                        "name": "read_file",
                        "arguments_json": "{\"path\":\"./src/app.rs\"}"
                    }]
                },
                {
                    "role": "tool_result",
                    "tool_call_id": "call_r1",
                    "tool_name": "read_file",
                    "is_error": false,
                    "content_text": format!("fn app_v1() {{ /* quantum_flux_capacitor {} */ }}", "a".repeat(9_000))
                }
            ]
        }),
    );
    assert_eq!(g1["seq_start"], 1);
    assert_eq!(g1["seq_end"], 3);
    assert_eq!(g1["turn_group_id"], 1);
    assert_eq!(g1["saved_l0_start_group"], 1);

    // Group 2: under single-group cap (3600) by itself, while g1 + g2 exceeds b_l0_high (3600),
    // so Group 1 sweeps into L1 and seq=3 gets tombstoned by Group 2's fresh read_file of src/app.rs.
    let g2 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 1002,
            "b_hist_tokens": 6_000,
            "policy": "coding_react",
            "spans": [
                {"role": "user", "content_text": format!("Second round {}", "x".repeat(9_000))},
                {
                    "role": "tool_result",
                    "tool_call_id": "call_r2",
                    "tool_name": "read_file",
                    "tool_arguments_json": "{\"path\":\"src/app.rs\"}",
                    "is_error": false,
                    "content_text": format!("fn app_v2() {{ /* {} */ }}", "b".repeat(1_200))
                }
            ]
        }),
    );
    assert_eq!(g2["turn_group_id"], 2);
    assert_eq!(g2["saved_l0_start_group"], 2);

    let meta_after_g2 = load_meta(&mut store, &owner(CONV_ID, 0)).expect("load meta");
    assert_eq!(
        meta_after_g2.pinned_tombstones.get(&3),
        Some(&5),
        "seq=3 full read of src/app.rs must be tombstoned by seq=5"
    );

    // Group 3: new User query mentioning quantum_flux_capacitor & 数据库索引 receives passive recall!
    let g3 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 1003,
            "b_hist_tokens": 20_000,
            "policy": "coding_react",
            "spans": [
                {"role": "user", "content_text": "What happened to quantum_flux_capacitor and 数据库索引?"}
            ]
        }),
    );
    assert_eq!(g3["turn_group_id"], 3);
    let recalled_user_span = read_span(&mut store, &owner(CONV_ID, 0), 6)
        .expect("read span 6")
        .expect("span 6 exists");
    let recall_text = recalled_user_span
        .l0_recalled_attachment
        .as_deref()
        .expect("passive recall must attach archived hit from Group 1");
    assert!(recall_text.contains("<recalled_archive_evidence"));
    assert!(recall_text.contains("[seq=1]") || recall_text.contains("[seq=3]"));

    // Group 4 with POLICY_SUBAGENT_SWARM (passive recall disabled) attaches nothing.
    let g4 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 1004,
            "b_hist_tokens": 20_000,
            "policy": "subagent_swarm",
            "spans": [
                {"role": "user", "content_text": "Ask again about quantum_flux_capacitor"}
            ]
        }),
    );
    assert_eq!(g4["turn_group_id"], 4);
    let swarm_span = read_span(&mut store, &owner(CONV_ID, 0), 7)
        .expect("read span 7")
        .expect("span 7 exists");
    assert_eq!(swarm_span.l0_recalled_attachment, None);

    // ColdHandoff compile_view degrades ALL spans to L1/Tombstone and reads ZERO SPAN_NAMESPACE blobs
    // because every span's inline l1_preview fits within MAX_INLINE_L1_PREVIEW_BYTES (4096B)!
    store.clear_read_log();
    let cold_view_val = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "mode": "cold_handoff",
            "system_prompt": "sys"
        }),
    );
    let cold_view: CompiledContextView =
        serde_json::from_value(cold_view_val).expect("compiled view deserializes");
    assert_eq!(
        store.read_count_in(SPAN_NAMESPACE),
        0,
        "ColdHandoff with inline l1_preview must not load full SPAN_NAMESPACE blobs"
    );
    assert!(cold_view.messages.iter().any(|m| matches!(
        m,
        WireMessage::ToolResult { content, .. } if content.contains("[SupersededReceipt seq=3:")
    )));

    // Oversized l1_preview (> 4096B via many tool calls) sets l1_preview=None, so compile_view
    // and load_slice transparently fall back to read_span!
    let many_calls: Vec<Value> = (0..25)
        .map(|i| {
            json!({
                "id": format!("big_call_{i:02}"),
                "name": "write_file",
                "arguments_json": format!(r#"{{"path":"src/file_{i:02}.rs","note":"{}"}}"#, "p".repeat(200))
            })
        })
        .collect();
    let g5 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 1005,
            "b_hist_tokens": 20_000,
            "spans": [{
                "role": "assistant",
                "content_text": "batch edits",
                "tool_calls": many_calls,
                "reasoning_blocks": [{"text": "thinking", "signature": "sig_live"}]
            }]
        }),
    );
    let big_seq = g5["seq_start"].as_u64().expect("seq_start");

    store.clear_read_log();
    let cold2 = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "mode": "cold_handoff",
            "system_prompt": "sys"
        }),
    );
    assert!(cold2["messages"].as_array().expect("cold2 messages").len() > 1);
    assert_eq!(
        store.read_count_in(SPAN_NAMESPACE),
        1,
        "only the oversized-preview span should fall back to SPAN_NAMESPACE read"
    );

    // LoadSlice EpisodeSpans covers both inline-preview spans and the fallback full-span read.
    let slice_val = exec_op(
        &mut store,
        "turn.compaction.load_slice",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "kind": "episode_spans",
            "seq_start": 1,
            "seq_end": big_seq
        }),
    );
    assert_eq!(slice_val["actual_seq_end"].as_u64(), Some(big_seq));
    assert_eq!(slice_val["truncated"].as_bool(), Some(false));
    assert_eq!(
        slice_val["items"].as_array().expect("items array").len(),
        big_seq as usize
    );
}

#[test]
fn ops_seal_episode_seal_era_cas_fences_staging_and_archive_snapshot() {
    let mut store = MemoryLedgerStore::new("tenant-1");

    // Seed legacy compaction_archive summary -> visible as Episode #0 before episode 1 is sealed!
    store.legacy_summaries.insert(
        CONV_ID.to_owned(),
        "  Legacy summary prior to ledger  ".to_owned(),
    );

    let pre_view_val = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "system_prompt": "sys"
        }),
    );
    let pre_view: CompiledContextView = serde_json::from_value(pre_view_val).expect("view");
    assert!(pre_view.messages.iter().any(|m| matches!(
        m,
        WireMessage::User { content, is_meta: true, .. }
            if content.contains("[Episode #0 | seq=0..=0] Legacy summary prior to ledger")
    )));

    // ArchiveSnapshot also surfaces Episode #0 when latest_episode_id == 0 && after_episode_id == 0.
    let pre_snap = exec_op(
        &mut store,
        "turn.compaction.load_slice",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "kind": "archive_snapshot"
        }),
    );
    assert_eq!(pre_snap["episodes"].as_array().expect("eps").len(), 1);
    assert_eq!(pre_snap["episodes"][0]["episode_id"], 0);

    // Non-root frame never imports legacy Episode #0.
    let child_pre_view = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "frame_id": 1,
            "system_prompt": "sys"
        }),
    );
    assert_eq!(
        child_pre_view["messages"].as_array().expect("msgs").len(),
        1
    );

    // Sealing with no spans fails with StaleCasRejected.
    let empty_seal_err = parse_op(
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 2],
            "fallback_deterministic": true,
            "b_hist_tokens": 50_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(empty_seal_err.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        empty_seal_err
            .get_ref()
            .and_then(|e| e.downcast_ref::<StaleCasRejected>()),
        Some(&StaleCasRejected)
    );
    assert_eq!(StaleCasRejected.to_string(), "StaleCasRejected");

    // Append 32 two-span groups (64 spans total) and seal 32 episodes so we can exercise
    // model summary sealing, deterministic fallback sealing, CAS checks, and chained era rollups!
    for g in 1..=32u64 {
        let res = exec_op(
            &mut store,
            "turn.ledger.append_group",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": CONV_ID,
                "created_at_ms": 2_000 + g,
                "b_hist_tokens": 100_000,
                "spans": [
                    {"role": "user", "content_text": format!("Task step {g} in src/mod_{g}.rs")},
                    {"role": "assistant", "content_text": format!("Completed step {g}")}
                ]
            }),
        );
        assert_eq!(res["turn_group_id"], g);
    }

    // Splitting a multi-span TurnGroup (seq 1..=1 instead of 1..=2) is rejected as InvalidInput.
    let split_err = parse_op(
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 1],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(split_err.kind(), io::ErrorKind::InvalidInput);

    // Malformed episode_payload checks (non-object, bad schema_version, mismatched range, empty narrative).
    for bad_ep in [
        json!("not-object"),
        json!({"schema_version": "wrong", "covered_seq_start": 1, "covered_seq_end": 2, "objective_narrative": "ok"}),
        json!({"schema_version": "tofu.episode-seal/v1", "covered_seq_start": 1, "covered_seq_end": 4, "objective_narrative": "ok"}),
        json!({"schema_version": "tofu.episode-seal/v1", "covered_seq_start": 1, "covered_seq_end": 2, "objective_narrative": "   "}),
    ] {
        let err = parse_op(
            "turn.compaction.seal_episode",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": CONV_ID,
                "expected_prev_sealed_seq": 0,
                "covered_seq_start": 1,
                "covered_seq_end": 2,
                "episode_payload": bad_ep,
                "b_hist_tokens": 100_000
            }),
        )
        .execute_on(&mut store)
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // Seal Episode #1 using model summary payload -> staged (projected_sealed_seq remains 0!)
    // and mirrored into compatibility archive_mirrors!
    let ep1 = exec_op(
        &mut store,
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 2],
            "episode_payload": valid_episode_payload(1, 2, "Sealed episode one"),
            "created_at_ms": 3_001,
            "b_hist_tokens": 100_000
        }),
    );
    assert_eq!(ep1["episode_id"], 1);
    assert_eq!(ep1["sealed_seq"], 2);
    assert_eq!(ep1["projected_sealed_seq"], 0);
    assert_eq!(ep1["origin"], "async_model_summary");
    assert_eq!(store.archive_mirrors.len(), 1);

    // Replaying the same expected_prev_sealed_seq=0 returns StaleCasRejected!
    let stale_ep = parse_op(
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 2],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(stale_ep.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        stale_ep
            .get_ref()
            .and_then(|e| e.downcast_ref::<StaleCasRejected>()),
        Some(&StaleCasRejected)
    );

    // Non-contiguous start seq (5 instead of 3) also returns StaleCasRejected!
    let gap_ep = parse_op(
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_sealed_seq": 2,
            "covered_seq_range": [5, 6],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(gap_ep.kind(), io::ErrorKind::WouldBlock);

    // Seal Episodes 2..=32 (alternating model summary & deterministic fallback).
    for ep_id in 2..=32u64 {
        let prev = (ep_id - 1) * 2;
        let start = prev + 1;
        let end = ep_id * 2;
        let use_fallback = ep_id % 2 == 0;
        let payload = if use_fallback {
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": CONV_ID,
                "expected_prev_sealed_seq": prev,
                "covered_seq_range": [start, end],
                "fallback_deterministic": true,
                "created_at_ms": 3_000 + ep_id,
                "b_hist_tokens": 100_000
            })
        } else {
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": CONV_ID,
                "expected_prev_sealed_seq": prev,
                "covered_seq_range": [start, end],
                "episode_payload": valid_episode_payload(start, end, &format!("Episode {ep_id}")),
                "created_at_ms": 3_000 + ep_id,
                "b_hist_tokens": 100_000
            })
        };
        let res = exec_op(&mut store, "turn.compaction.seal_episode", payload);
        assert_eq!(res["episode_id"], ep_id);
        assert_eq!(
            res["origin"],
            if use_fallback {
                "deterministic_fallback"
            } else {
                "async_model_summary"
            }
        );
    }
    assert_eq!(store.archive_mirrors.len(), 32);

    // LoadSlice EraEpisodes reads episodes 1..=16.
    let era_slice = exec_op(
        &mut store,
        "turn.compaction.load_slice",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "kind": "era_episodes",
            "episode_start": 1,
            "episode_end": 16
        }),
    );
    assert_eq!(era_slice["episodes"].as_array().expect("16 eps").len(), 16);

    // SealEra error paths: >64 episodes, missing episode, stale CAS, non-contiguous start, bad payload.
    let too_wide_era = parse_op(
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [1, 65],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(too_wide_era.kind(), io::ErrorKind::InvalidInput);

    let missing_ep_era = parse_op(
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [1, 40],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(missing_ep_era.kind(), io::ErrorKind::WouldBlock);

    let gap_era = parse_op(
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [2, 17],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(gap_era.kind(), io::ErrorKind::WouldBlock);

    for bad_era in [
        json!(123),
        json!({"schema_version": "bad", "covered_episode_start": 1, "covered_episode_end": 16, "macro_summary": "ok"}),
        json!({"schema_version": "tofu.era-rollup/v1", "covered_episode_start": 1, "covered_episode_end": 15, "macro_summary": "ok"}),
        json!({"schema_version": "tofu.era-rollup/v1", "covered_episode_start": 1, "covered_episode_end": 16, "macro_summary": "  "}),
    ] {
        let err = parse_op(
            "turn.compaction.seal_era",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": CONV_ID,
                "expected_prev_era_covered_ep": 0,
                "covered_episode_start": 1,
                "covered_episode_end": 16,
                "era_payload": bad_era,
                "b_hist_tokens": 100_000
            }),
        )
        .execute_on(&mut store)
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // Seal Era #1 (1..=16) via model summary -> returns follow-up era_rollup_ticket for 17..=32!
    let era1 = exec_op(
        &mut store,
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [1, 16],
            "era_payload": valid_era_payload(1, 16, "Macro summary of first 16 episodes"),
            "created_at_ms": 4_001,
            "b_hist_tokens": 100_000
        }),
    );
    assert_eq!(era1["era_id"], 1);
    assert_eq!(era1["covered_episode_end"], 16);
    assert_eq!(era1["projected_era_id_upto"], 0);
    assert_eq!(
        era1["era_rollup_ticket"]["expected_prev_era_covered_ep"],
        16
    );
    assert_eq!(era1["era_rollup_ticket"]["episode_range"], json!([17, 32]));

    // Replaying stale expected_prev_era_covered_ep=0 fails with StaleCasRejected.
    let stale_era = parse_op(
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [1, 16],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(stale_era.kind(), io::ErrorKind::WouldBlock);

    // Seal Era #2 (17..=32) via deterministic fallback -> no more ticket.
    let era2 = exec_op(
        &mut store,
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "expected_prev_era_covered_ep": 16,
            "covered_episode_range": [17, 32],
            "fallback_deterministic": true,
            "created_at_ms": 4_002,
            "b_hist_tokens": 100_000
        }),
    );
    assert_eq!(era2["era_id"], 2);
    assert_eq!(era2["era_rollup_ticket"], Value::Null);

    // ArchiveSnapshot incremental query: after_episode_id=30, after_era_id=1.
    let snap = exec_op(
        &mut store,
        "turn.compaction.load_slice",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "kind": "archive_snapshot",
            "after_episode_id": 30,
            "after_era_id": 1
        }),
    );
    assert_eq!(snap["episodes"].as_array().expect("2 eps").len(), 2);
    assert_eq!(snap["eras"].as_array().expect("1 era").len(), 1);
    assert_eq!(snap["latest_episode_id"], 32);
    assert_eq!(snap["latest_era_id"], 2);

    // ColdHandoff sees staged eras (1 & 2) immediately while Normal waits for settle_cold_resume.
    let cold_val = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "mode": "cold_handoff",
            "system_prompt": "sys"
        }),
    );
    let cold_view: CompiledContextView = serde_json::from_value(cold_val).expect("cold view");
    assert!(cold_view.messages.iter().any(|m| matches!(
        m,
        WireMessage::User { content, is_meta: true, .. }
            if content.contains("[Era #1 | ep=1..=16") && content.contains("[Era #2 | ep=17..=32")
    )));
}

#[test]
fn ops_rule_board_subframes_recall_acls_and_legacy_working_facts_migration() {
    let mut store = MemoryLedgerStore::new("tenant-prod");

    // 1. Seed legacy working_facts_v1 under the null-tenant fallback digest to test BOTH
    //    tenant-specific miss + null-tenant hit, plus filtering of inactive/withdrawn/unavailable/empty facts.
    let null_digest = working_facts_digest(AUTH_OWNER, Value::Null, CONV_ID);
    store.working_facts.insert(
        null_digest,
        json!({
            "conversationId": CONV_ID,
            "facts": {
                "Primary Key!": {"active": true, "status": "active", "text": "  Use Rust only  "},
                "inactive_fact": {"active": false, "text": "ignore me"},
                "withdrawn_fact": {"active": true, "status": "withdrawn", "text": "ignore withdrawn"},
                "unavail_fact": {"active": true, "status": "unavailable", "text": "ignore unavail"},
                "empty_fact": {"active": true, "text": "   "},
                "non_obj": "skip",
                "no_text": {"active": true}
            }
        }),
    );

    // Append one group so settle_cold_resume advances saved_l0_start_group too.
    let g1 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "created_at_ms": 5_000,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "hello root frame"}]
        }),
    );
    assert_eq!(g1["seq_start"], 1);

    let settled = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "settle_cold_resume",
            "created_at_ms": 5_001,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(settled["op"], "settle_cold_resume");
    assert_eq!(settled["saved_l0_start_group"], 2);

    let migrated_rules = load_rules(&mut store, CONV_ID, FrameId(0)).expect("load migrated rules");
    assert_eq!(migrated_rules.entries.len(), 1);
    assert_eq!(
        migrated_rules
            .active_snapshot()
            .get("wf-primary-key-")
            .map(String::as_str),
        Some("Use Rust only")
    );

    // Second settle_cold_resume is a one-time guard (does not overwrite existing RuleBoard).
    let mut_res = exec_op(
        &mut store,
        "turn.rule_board.mutate",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "set",
            "key": "coding.style",
            "value": "strict",
            "updated_by_seq": 1
        }),
    );
    assert_eq!(mut_res["changed"], true);
    assert_eq!(mut_res["revision"], 2);

    // Idempotent repeat mutation -> changed=false, revision unchanged.
    let noop_res = exec_op(
        &mut store,
        "turn.rule_board.mutate",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "set",
            "key": "coding.style",
            "value": "strict",
            "updated_by_seq": 1
        }),
    );
    assert_eq!(noop_res["changed"], false);
    assert_eq!(noop_res["revision"], 2);

    // Remove rule -> changed=true, revision=3.
    let rm_res = exec_op(
        &mut store,
        "turn.rule_board.mutate",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "remove",
            "key": "wf-primary-key-",
            "updated_by_seq": 2
        }),
    );
    assert_eq!(rm_res["changed"], true);
    assert_eq!(rm_res["revision"], 3);

    // 2. Subframe Enter (auto-allocated id=1, then id=2), conflict guards, Fold & duplicate Fold.
    let enter1 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "enter",
            "created_at_ms": 5_010,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(enter1["op"], "enter");
    assert_eq!(enter1["frame_id"], 1);
    assert_eq!(enter1["parent_frame_id"], 0);
    assert_eq!(enter1["rule_revision"], 3);

    // Re-entering empty child frame 1 under same parent is idempotent.
    let reenter_empty = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "enter",
            "parent_frame_id": 0,
            "child_frame_id": 1,
            "created_at_ms": 5_011,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(reenter_empty["frame_id"], 1);

    // Entering child frame 1 under a DIFFERENT parent is refused with AlreadyExists.
    let wrong_parent = parse_op(
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "enter",
            "parent_frame_id": 2,
            "child_frame_id": 1,
            "b_hist_tokens": 50_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(wrong_parent.kind(), io::ErrorKind::AlreadyExists);

    // Append a span into child frame 1 -> re-entering child frame 1 now fails with AlreadyExists.
    let child_span = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "frame_id": 1,
            "created_at_ms": 5_012,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "child secret detail"}]
        }),
    );
    assert_eq!(child_span["seq_start"], 1);
    let non_empty_reenter = parse_op(
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "enter",
            "parent_frame_id": 0,
            "child_frame_id": 1,
            "b_hist_tokens": 50_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(non_empty_reenter.kind(), io::ErrorKind::AlreadyExists);

    // Allocate a second child frame (id=2).
    let enter2 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "enter",
            "created_at_ms": 5_013,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(enter2["frame_id"], 2);

    // 3. Cross-frame RecallSpan ACLs:
    //    - Root (caller=0) MAY read child frame 1.
    //    - Child 1 (caller=1) MAY read itself.
    //    - Child 2 (caller=2) CANNOT read child 1 OR root 0 (PermissionDenied).
    let root_reads_child = exec_op(
        &mut store,
        "turn.ledger.recall_span",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "frame_id": 1,
            "caller_frame_id": 0,
            "seq_start": 1
        }),
    );
    assert_eq!(root_reads_child["span_count"], 1);
    assert!(root_reads_child["page_text"]
        .as_str()
        .expect("page_text")
        .contains("child secret detail"));

    let self_read = exec_op(
        &mut store,
        "turn.ledger.recall_span",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "frame_id": 1,
            "caller_frame_id": 1,
            "seq_start": 0
        }),
    );
    assert_eq!(self_read["span_count"], 1);

    let sibling_denied = parse_op(
        "turn.ledger.recall_span",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "frame_id": 1,
            "caller_frame_id": 2,
            "seq_start": 1
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(sibling_denied.kind(), io::ErrorKind::PermissionDenied);

    let upward_denied = parse_op(
        "turn.ledger.recall_span",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "frame_id": 0,
            "caller_frame_id": 1,
            "seq_start": 1
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(upward_denied.kind(), io::ErrorKind::PermissionDenied);

    // 4. Fold child 1 with default receipt text, then re-fold -> idempotent duplicate: true.
    assert!(!has_subframe_receipt(&mut store, &owner(CONV_ID, 0), FrameId(1)).expect("check"));
    let fold1 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "fold",
            "child_frame_id": 1,
            "created_at_ms": 5_020,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(fold1["op"], "fold");
    assert_eq!(fold1["child_frame_id"], 1);
    assert!(has_subframe_receipt(&mut store, &owner(CONV_ID, 0), FrameId(1)).expect("check"));

    let fold1_dup = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "fold",
            "child_frame_id": 1,
            "created_at_ms": 5_021,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(fold1_dup["duplicate"], true);

    // Fold child 2 with explicit custom receipt_text.
    let fold2 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": CONV_ID,
            "op": "fold",
            "child_frame_id": 2,
            "receipt_text": "Custom child-2 verdict: all green",
            "created_at_ms": 5_022,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(fold2["child_frame_id"], 2);
    let receipt_seq = fold2["receipt"]["seq_start"].as_u64().expect("seq");
    let receipt_span = read_span(&mut store, &owner(CONV_ID, 0), receipt_seq)
        .expect("read")
        .expect("present");
    assert_eq!(
        receipt_span.content_text,
        "Custom child-2 verdict: all green"
    );

    // 5. Working facts migration with mismatched conversationId is safely ignored.
    let other_conv = "conv-mismatch-wf";
    let tenant_digest = working_facts_digest(AUTH_OWNER, json!("tenant-prod"), other_conv);
    store.working_facts.insert(
        tenant_digest,
        json!({
            "conversationId": "different-conversation",
            "facts": {"k1": {"active": true, "text": "must not import"}}
        }),
    );
    let mismatch_settle = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": other_conv,
            "op": "settle_cold_resume",
            "created_at_ms": 5_030,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(mismatch_settle["op"], "settle_cold_resume");
    assert!(load_rules(&mut store, other_conv, FrameId(0))
        .expect("rules")
        .entries
        .is_empty());
}

#[test]
fn ops_emergency_sync_fallbacks_blob_reclamation_slimming_and_recall_fallback() {
    let mut store = MemoryLedgerStore::new("tenant-1");
    let conv = "conv-cold-horizon";
    let root = owner(conv, 0);

    // 1. Append 5 groups (User + Assistant + ToolResult each = 15 spans).
    for g in 1..=5u64 {
        let res = exec_op(
            &mut store,
            "turn.ledger.append_group",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": conv,
                "created_at_ms": 6_000 + g,
                "b_hist_tokens": 100_000,
                "spans": [
                    {"role": "user", "content_text": format!("User prompt {g}")},
                    {
                        "role": "assistant",
                        "content_text": format!("Assistant reply {g} {}", "a".repeat(2_200)),
                        "tool_calls": [{
                            "id": format!("tc_{g}"),
                            "name": "run_command",
                            "arguments_json": format!("{{\"command\":\"echo {g}\"}}")
                        }]
                    },
                    {
                        "role": "tool_result",
                        "tool_call_id": format!("tc_{g}"),
                        "tool_name": "run_command",
                        "is_error": g == 1,
                        "content_text": if g == 1 {
                            format!("{}\nerror[E0425]: metric missing\n[exit code: 1]", "progress\n".repeat(180))
                        } else {
                            format!("Tool output {g} {}", "t".repeat(1_500))
                        }
                    }
                ]
            }),
        );
        assert_eq!(res["turn_group_id"], g);
    }

    // 2. Drive emergency ladder via append_group with tight b_hist_tokens=4_096 so
    //    sync_fallback_episode_ranges fires inside apply_sync_fallbacks!
    let emerg = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 6_050,
            "b_hist_tokens": 4_096,
            "spans": [
                {"role": "user", "content_text": format!("Big user turn {}", "u".repeat(12_000))},
                {"role": "assistant", "content_text": format!("Big assistant {}", "z".repeat(6_000))}
            ]
        }),
    );
    let sync_eps = emerg["sync_fallback_episode_ranges"]
        .as_array()
        .expect("sync_fallback_episode_ranges array");
    assert!(
        !sync_eps.is_empty(),
        "tight budget must trigger synchronous fallback episode synthesis"
    );
    assert!(emerg["latest_episode_id"].as_u64().expect("ep id") >= 1);

    let archived = exec_op(
        &mut store,
        "turn.compaction.load_slice",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv, "kind": "archive_snapshot"}),
    );
    let thread = archived["episodes"][0]["unresolved_threads"][0]
        .as_str()
        .unwrap();
    assert!(
        thread.contains("error[E0425]") && thread.contains("[exit code: 1]"),
        "{thread}"
    );

    // 3. Test offline slim_conversation_ledger (dry_run=true vs dry_run=false)
    //    AND zero-bytes fallback in doc_logical_bytes.
    let mut meta = load_meta(&mut store, &root).expect("load meta");
    meta.evicted_era_upto = 1;
    meta.evicted_seq_upto = 9; // groups 1..=3 (3 user + 3 assistant + 3 tool_result)
    meta.reclaimed_blob_seq_upto = 0;
    store_meta(&mut store, &root, &meta, 6_060).expect("store meta");

    // Force one span to report 0 logical bytes to cover the span_meta.content_bytes fallback branch.
    store
        .zero_logical_bytes_keys
        .insert((SPAN_NAMESPACE.to_owned(), span_doc_key(conv, 0, 2)));

    let dry_report =
        slim_conversation_ledger(&mut store, 1, AUTH_OWNER, conv, 6_061, true).expect("dry slim");
    assert_eq!(dry_report.frames_scanned, 1);
    assert_eq!(dry_report.blobs_reclaimed, 6); // 3 assistant + 3 tool_result; 3 user kept
    assert!(dry_report.bytes_reclaimed > 0);
    // Dry run must not delete any blobs or advance reclaimed_blob_seq_upto.
    assert!(read_span(&mut store, &root, 2).expect("read").is_some());
    assert_eq!(
        load_meta(&mut store, &root)
            .expect("meta")
            .reclaimed_blob_seq_upto,
        0
    );

    let live_report =
        slim_conversation_ledger(&mut store, 1, AUTH_OWNER, conv, 6_062, false).expect("live slim");
    assert_eq!(live_report, dry_report);
    assert_eq!(
        load_meta(&mut store, &root)
            .expect("meta")
            .reclaimed_blob_seq_upto,
        9
    );

    // Assistant (seq 2) & ToolResult (seq 3) blobs were reclaimed, while User (seq 1) blob stays!
    assert!(read_span(&mut store, &root, 1)
        .expect("read user")
        .is_some());
    assert!(read_span(&mut store, &root, 2)
        .expect("read asst")
        .is_none());
    assert!(read_span(&mut store, &root, 3)
        .expect("read tool")
        .is_none());

    // Re-running slim_conversation_ledger is a no-op.
    let repeat_report =
        slim_conversation_ledger(&mut store, 1, AUTH_OWNER, conv, 6_063, false).expect("repeat");
    assert_eq!(
        repeat_report,
        LedgerSlimReport {
            frames_scanned: 1,
            blobs_reclaimed: 0,
            bytes_reclaimed: 0,
        }
    );

    // 4. RecallSpan on reclaimed Assistant & ToolResult spans falls back cleanly to inline L1 preview!
    let recalled = exec_op(
        &mut store,
        "turn.ledger.recall_span",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "seq_start": 2,
            "seq_end": 3
        }),
    );
    assert_eq!(recalled["span_count"], 2);
    assert_eq!(recalled["reclaimed_cold_horizon"], true);
    let page_text = recalled["page_text"].as_str().expect("page_text");
    assert!(page_text.contains("[reclaimed cold-horizon raw span; showing L1 preview]"));
    assert!(page_text.contains("ToolCall id=tc_1 name=run_command"));

    // 5. Direct reclaim_cold_horizon_span_blobs: advances from 9 to 12 (reclaims seq 11 & 12).
    let mut meta2 = load_meta(&mut store, &root).expect("meta");
    meta2.evicted_seq_upto = 12;
    let reclaimed_count =
        reclaim_cold_horizon_span_blobs(&mut store, &root, &mut meta2).expect("reclaim");
    assert_eq!(reclaimed_count, 2);
    assert_eq!(meta2.reclaimed_blob_seq_upto, 12);
    // Idempotent when already caught up.
    let zero_more =
        reclaim_cold_horizon_span_blobs(&mut store, &root, &mut meta2).expect("reclaim noop");
    assert_eq!(zero_more, 0);

    // 6. Legacy RecallSpan fallback when SPAN_META_NAMESPACE row is missing (only SPAN_NAMESPACE exists).
    let legacy_conv = "conv-no-meta";
    let legacy_span = make_span(1, 1, SpanRole::User, "legacy raw span without meta");
    store
        .write_doc(
            SPAN_NAMESPACE,
            &span_doc_key(legacy_conv, 0, 1),
            &serde_json::to_value(&legacy_span).expect("encode"),
            1,
        )
        .expect("write raw span");
    let legacy_recall = exec_op(
        &mut store,
        "turn.ledger.recall_span",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": legacy_conv,
            "seq_start": 1
        }),
    );
    assert_eq!(legacy_recall["span_count"], 1);
    assert_eq!(legacy_recall["reclaimed_cold_horizon"], false);
    assert!(legacy_recall["page_text"]
        .as_str()
        .expect("page")
        .contains("legacy raw span without meta"));
}

#[test]
fn ops_reset_frame_preserves_untouched_invariant_deletes_mirrors_and_isolates_children() {
    let mut store = MemoryLedgerStore::new("tenant-1");
    let conv = "conv-reset-test";
    let root = owner(conv, 0);

    // 1. Resetting an untouched conversation returns 0 and MUST NOT seed HEAD/META/RULE_BOARD!
    let untouched = reset_frame(&mut store, &root, 7_000).expect("untouched reset");
    assert_eq!(untouched, 0);
    assert_eq!(store.doc_count_in(HEAD_NAMESPACE), 0);
    assert_eq!(store.doc_count_in(META_NAMESPACE), 0);
    assert_eq!(store.doc_count_in(RULE_BOARD_NAMESPACE), 0);

    // 2. Populate root frame with spans, rule board, episode + mirror, and a folded child frame.
    let root_append = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 7_001,
            "b_hist_tokens": 50_000,
            "spans": [
                {"role": "user", "content_text": "root turn 1"},
                {"role": "assistant", "content_text": "root reply 1"}
            ]
        }),
    );
    assert_eq!(root_append["seq_end"], 2);
    let rule_res = exec_op(
        &mut store,
        "turn.rule_board.mutate",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "op": "set",
            "key": "env",
            "value": "staging",
            "updated_by_seq": 1
        }),
    );
    assert_eq!(rule_res["changed"], true);
    let ep_res = exec_op(
        &mut store,
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 2],
            "fallback_deterministic": true,
            "created_at_ms": 7_002,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(ep_res["episode_id"], 1);
    let enter_res = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "op": "enter",
            "child_frame_id": 1,
            "created_at_ms": 7_003,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(enter_res["frame_id"], 1);
    let child_append = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "frame_id": 1,
            "created_at_ms": 7_004,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "child transcript stays intact"}]
        }),
    );
    assert_eq!(child_append["seq_start"], 1);
    let fold_res = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "op": "fold",
            "child_frame_id": 1,
            "created_at_ms": 7_005,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(fold_res["child_frame_id"], 1);
    assert_eq!(store.archive_mirrors.len(), 1);
    assert!(has_subframe_receipt(&mut store, &root, FrameId(1)).expect("receipt"));

    // Reset root frame: retires root spans/episodes/terms/receipts, deletes rule_board doc,
    // deletes mirror (returns 1), AND leaves child frame 1 completely readable!
    let removed_mirrors = reset_frame(&mut store, &root, 7_010).expect("reset root");
    assert_eq!(removed_mirrors, 1);
    assert!(store.archive_mirrors.is_empty());
    assert!(!has_subframe_receipt(&mut store, &root, FrameId(1)).expect("receipt cleared"));
    assert!(read_span(&mut store, &root, 1).expect("read").is_none());
    assert_eq!(
        load_meta(&mut store, &root)
            .expect("meta")
            .latest_episode_id,
        0
    );
    assert!(store
        .read_doc(RULE_BOARD_NAMESPACE, &frame_doc_key(conv, 0))
        .expect("read")
        .is_none());

    // Child frame 1 transcript survived untouched.
    let child_owner = owner(conv, 1);
    let child_span = read_span(&mut store, &child_owner, 1)
        .expect("read child")
        .expect("child span intact");
    assert_eq!(child_span.content_text, "child transcript stays intact");

    // Resetting child frame 1 preserves its `parent_frame` link to FrameId(0).
    let child_removed = reset_frame(&mut store, &child_owner, 7_011).expect("reset child");
    assert_eq!(child_removed, 0);
    let child_meta = load_meta(&mut store, &child_owner).expect("child meta");
    assert_eq!(child_meta.parent_frame, Some(FrameId(0)));
    assert!(read_span(&mut store, &child_owner, 1)
        .expect("read child after reset")
        .is_none());

    // CONVERSATION_SCOPED_NAMESPACES includes all 10 ledger namespaces.
    assert_eq!(CONVERSATION_SCOPED_NAMESPACES.len(), 10);
    assert!(CONVERSATION_SCOPED_NAMESPACES.contains(&SUBFRAME_RECEIPT_NAMESPACE));
}

#[test]
fn ops_corrupt_documents_return_invalid_data_errors() {
    let conv = "conv-corrupt";
    let root = owner(conv, 0);
    let fkey = frame_doc_key(conv, 0);
    let skey = span_doc_key(conv, 0, 1);

    // 1. Corrupt META_NAMESPACE.
    let mut store = MemoryLedgerStore::new("t1");
    store
        .write_doc(META_NAMESPACE, &fkey, &json!({"corrupt": true}), 1)
        .expect("seed");
    assert_eq!(
        load_meta(&mut store, &root).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        slim_conversation_ledger(&mut store, 1, AUTH_OWNER, conv, 10, true)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    // 2. Corrupt RULE_BOARD_NAMESPACE.
    let mut store = MemoryLedgerStore::new("t1");
    store
        .write_doc(RULE_BOARD_NAMESPACE, &fkey, &json!({"corrupt": true}), 1)
        .expect("seed");
    assert_eq!(
        load_rules(&mut store, conv, FrameId(0)).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    // 3. Corrupt HEAD_NAMESPACE.
    let mut store = MemoryLedgerStore::new("t1");
    store
        .write_doc(HEAD_NAMESPACE, &fkey, &json!({"corrupt": true}), 1)
        .expect("seed");
    let head_err = parse_op(
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "hi"}]
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(head_err.kind(), io::ErrorKind::InvalidData);

    // 4. Corrupt SPAN_NAMESPACE.
    let mut store = MemoryLedgerStore::new("t1");
    store
        .write_doc(SPAN_NAMESPACE, &skey, &json!({"corrupt": true}), 1)
        .expect("seed");
    assert_eq!(
        read_span(&mut store, &root, 1).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    // 5. Corrupt SPAN_META_NAMESPACE.
    let mut store = MemoryLedgerStore::new("t1");
    store
        .write_doc(SPAN_META_NAMESPACE, &skey, &json!({"corrupt": true}), 1)
        .expect("seed");
    let sm_err = parse_op(
        "turn.ledger.compile_view",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv}),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(sm_err.kind(), io::ErrorKind::InvalidData);

    // 6. Corrupt EPISODE_NAMESPACE & ERA_NAMESPACE.
    let mut store = MemoryLedgerStore::new("t1");
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.latest_episode_id = 1;
    meta.projected_sealed_seq = 2;
    meta.latest_era_id = 1;
    meta.projected_era_id_upto = 1;
    store_meta(&mut store, &root, &meta, 1).expect("meta");
    store
        .write_doc(ERA_NAMESPACE, &skey, &json!({"corrupt": true}), 1)
        .expect("corrupt era");
    let era_err = parse_op(
        "turn.ledger.compile_view",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv}),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(era_err.kind(), io::ErrorKind::InvalidData);

    store.delete_doc(ERA_NAMESPACE, &skey).expect("del era");
    meta.latest_era_id = 0;
    meta.projected_era_id_upto = 0;
    store_meta(&mut store, &root, &meta, 2).expect("meta");
    store
        .write_doc(EPISODE_NAMESPACE, &skey, &json!({"corrupt": true}), 1)
        .expect("corrupt ep");
    let ep_err = parse_op(
        "turn.ledger.compile_view",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv}),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(ep_err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn ops_storage_io_error_propagation_across_all_ledger_store_seams() {
    let conv = "conv-faults";
    let root = owner(conv, 0);

    // Seed one baseline conversation with a group, episode, and child frame.
    let mut base = MemoryLedgerStore::new("tenant-fault");
    let seed = exec_op(
        &mut base,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 8_001,
            "b_hist_tokens": 50_000,
            "spans": [
                {"role": "user", "content_text": "alpha_fault_term"},
                {"role": "assistant", "content_text": "reply_fault_term"}
            ]
        }),
    );
    assert_eq!(seed["seq_end"], 2);

    // Move the seed before L0 so passive recall must query the term index
    // and propagate the reverse-scan fault below.
    let settled = exec_op(
        &mut base,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER, "conversation_id": conv,
            "op": "settle_cold_resume", "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(settled["saved_l0_start_group"], 2);

    // 1. ReadDoc fault on META_NAMESPACE propagates from compile_view.
    base.inject_fault(
        FaultTarget::ReadDoc(META_NAMESPACE.to_owned()),
        io::ErrorKind::BrokenPipe,
        "meta read broken",
    );
    let err = parse_op(
        "turn.ledger.compile_view",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv}),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);

    // 2. WriteDoc fault on SPAN_NAMESPACE propagates from append_group.
    base.inject_fault(
        FaultTarget::WriteDoc(SPAN_NAMESPACE.to_owned()),
        io::ErrorKind::WriteZero,
        "span write failed",
    );
    let err = parse_op(
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "next"}]
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);

    // 3. PutRaw fault on SPAN_TERM_NAMESPACE propagates from append_group.
    base.inject_fault(
        FaultTarget::PutRaw(SPAN_TERM_NAMESPACE.to_owned()),
        io::ErrorKind::Interrupted,
        "term index write interrupted",
    );
    let err = parse_op(
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "indexable_token"}]
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);

    // 4. ScanRawKeysReverse fault propagates during passive recall on append_group.
    base.inject_fault(
        FaultTarget::ScanRawKeysReverse(SPAN_TERM_NAMESPACE.to_owned()),
        io::ErrorKind::TimedOut,
        "reverse scan timed out",
    );
    let err = parse_op(
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "alpha_fault_term"}]
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    // 5. LatestLegacySummary fault propagates from compile_view when latest_episode_id == 0.
    base.inject_fault(
        FaultTarget::LatestLegacySummary,
        io::ErrorKind::ConnectionReset,
        "legacy summary store reset",
    );
    let err = parse_op(
        "turn.ledger.compile_view",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv}),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);

    // 6. MirrorArchive fault propagates from seal_episode.
    base.inject_fault(
        FaultTarget::MirrorArchive,
        io::ErrorKind::PermissionDenied,
        "mirror denied",
    );
    let err = parse_op(
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 2],
            "fallback_deterministic": true,
            "b_hist_tokens": 50_000
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

    // 7. ReadWorkingFacts fault propagates from settle_cold_resume.
    base.inject_fault(
        FaultTarget::ReadWorkingFacts,
        io::ErrorKind::UnexpectedEof,
        "working facts eof",
    );
    let err = parse_op(
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "op": "settle_cold_resume",
            "b_hist_tokens": 50_000
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    // 8. GetRawExists fault propagates from fold.
    base.inject_fault(
        FaultTarget::GetRawExists(SUBFRAME_RECEIPT_NAMESPACE.to_owned()),
        io::ErrorKind::BrokenPipe,
        "receipt lookup failed",
    );
    let err = parse_op(
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "op": "fold",
            "child_frame_id": 1,
            "b_hist_tokens": 50_000
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);

    // 9. ScanDocRange fault propagates from load_slice.
    base.inject_fault(
        FaultTarget::ScanDocRange(SPAN_META_NAMESPACE.to_owned()),
        io::ErrorKind::NotConnected,
        "scan disconnected",
    );
    let err = parse_op(
        "turn.compaction.load_slice",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "kind": "episode_spans",
            "seq_start": 1,
            "seq_end": 2
        }),
    )
    .execute_on(&mut base)
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotConnected);

    // 10. DocLogicalBytes and DeleteDoc faults propagate from slim_conversation_ledger.
    let mut meta = load_meta(&mut base, &root).expect("meta");
    meta.evicted_seq_upto = 2;
    meta.reclaimed_blob_seq_upto = 0;
    store_meta(&mut base, &root, &meta, 8_010).expect("meta");

    base.inject_fault(
        FaultTarget::DocLogicalBytes(SPAN_NAMESPACE.to_owned()),
        io::ErrorKind::Interrupted,
        "bytes probe failed",
    );
    let err = slim_conversation_ledger(&mut base, 1, AUTH_OWNER, conv, 8_011, true).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);

    base.inject_fault(
        FaultTarget::DeleteDoc(SPAN_NAMESPACE.to_owned()),
        io::ErrorKind::WriteZero,
        "blob delete failed",
    );
    let err = slim_conversation_ledger(&mut base, 1, AUTH_OWNER, conv, 8_012, false).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);

    // 11. HasAnyInPrefix, RetirePrefix, and DeleteArchiveMirrors faults propagate from reset_frame.
    let mut empty_store = MemoryLedgerStore::new("t-empty");
    empty_store.inject_fault(
        FaultTarget::HasAnyInPrefix(SPAN_NAMESPACE.to_owned()),
        io::ErrorKind::TimedOut,
        "prefix probe timed out",
    );
    let err = reset_frame(&mut empty_store, &owner("fresh", 0), 8_020).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    base.inject_fault(
        FaultTarget::RetirePrefix(SPAN_NAMESPACE.to_owned()),
        io::ErrorKind::BrokenPipe,
        "retire prefix broken",
    );
    let err = reset_frame(&mut base, &root, 8_021).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);

    base.inject_fault_after(
        FaultTarget::DeleteArchiveMirrors,
        0,
        io::ErrorKind::ConnectionAborted,
        "mirror delete aborted",
    );
    let err = reset_frame(&mut base, &root, 8_022).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);

    base.clear_fault();
    assert_eq!(base.raw_count_in(SPAN_TERM_NAMESPACE), 0);
}

#[test]
fn span_ledger_rule_board_ignores_inactive_entries_in_snapshot() {
    let mut board = RuleBoard::default();
    assert!(board.mutate("active_key", Some("yes".to_owned()), 1));
    board.entries.insert(
        "tombstone_key".to_owned(),
        RuleEntry {
            key: "tombstone_key".to_owned(),
            active_value: None,
            updated_at_revision: 2,
            updated_by_seq: 2,
        },
    );
    let snap = board.active_snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap.get("active_key").map(String::as_str), Some("yes"));
    assert_eq!(snap.get("tombstone_key"), None);
}

#[test]
fn context_compiler_verbatim_tool_calls_and_micro_receipt_without_content_bytes() {
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(1);
    meta.forced_micro_stub_seqs.insert(2);

    let mut asst = make_span(1, 1, SpanRole::Assistant, "calling tool verbatim");
    asst.tool_calls = vec![ToolCallSpec {
        id: "call_raw".to_owned(),
        name: "write_file".to_owned(),
        arguments_json: r#"{"path":"a.rs","content":"full raw payload"}"#.to_owned(),
        arguments_l1_json: r#"{"path":"a.rs"}"#.to_owned(),
    }];
    let mut tool = make_span(
        2,
        1,
        SpanRole::ToolResult {
            tool_call_id: "call_raw".to_owned(),
            tool_name: "write_file".to_owned(),
            is_error: false,
        },
        "1234567890", // 10 bytes, content_bytes is None -> falls back to content_text.len()
    );
    tool.content_bytes = None;

    let view = compile_view_readonly(
        "SYS",
        CompileMode::Normal,
        &meta,
        &RuleBoard::default(),
        &[],
        &[],
        &[asst, tool],
    );
    match &view.messages[1] {
        WireMessage::Assistant { tool_calls, .. } => {
            assert_eq!(
                tool_calls[0].arguments_json,
                r#"{"path":"a.rs","content":"full raw payload"}"#
            );
        }
        other => panic!("expected verbatim assistant, got {other:?}"),
    }
    match &view.messages[2] {
        WireMessage::ToolResult { content, .. } => {
            assert_eq!(
                content,
                "[MicroReceipt seq=2 bytes=10 -- call recall_span(seq_start=2, seq_end=2)]"
            );
        }
        other => panic!("expected micro receipt fallback, got {other:?}"),
    }
}

#[test]
fn reconcile_watermarks_high_water_staged_sweep_and_step3_emergency_stubbing() {
    let mut rules = RuleBoard::default();
    assert!(rules.mutate("r1", Some("v1".to_owned()), 1));

    // 1. Step 2 high-water sweep triggered by `initial_l1 > b_l1_cap && has_staged`
    //    with `aggressive_file_tombstone: false` (no tombstones frozen in Step 2).
    let no_tomb_policy = LoopProjectionPolicy {
        aggressive_file_tombstone: false,
        ..POLICY_CODING_REACT
    };
    let same_file = LineageKey::FileFullRead {
        normalized_path: "src/main.rs".to_owned(),
    };
    let mut staged_meta = FrameMeta::new(FrameId(0), None);
    staged_meta.saved_l0_start_group = TurnGroupId(3);
    staged_meta.latest_sealed_seq = 1;
    staged_meta.projected_sealed_seq = 0;

    let staged_groups = vec![
        make_group(
            1,
            vec![make_header(1, SpanRoleKind::User, LineageKey::None, 50, 50)],
        ),
        make_group(
            2,
            vec![make_header(
                2,
                SpanRoleKind::ToolResult,
                same_file.clone(),
                3_000,
                3_000,
            )],
        ),
        make_group(
            3,
            vec![make_header(
                3,
                SpanRoleKind::ToolResult,
                same_file,
                100,
                100,
            )],
        ),
    ];
    let staged_out = reconcile_watermarks_on_commit(
        &mut staged_meta,
        &rules,
        &staged_groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        10_000, // b_l1_cap = 2_500; initial_l1 = 3_050 > 2_500 and has_staged = true
        &no_tomb_policy,
    );
    assert_eq!(staged_meta.projected_sealed_seq, 1);
    assert_eq!(staged_meta.anchored_rule_revision, 1);
    assert!(staged_meta.pinned_tombstones.is_empty());
    assert_eq!(
        staged_out.soft_seal_ticket,
        Some(SoftSealTicket {
            expected_prev_sealed_seq: 1,
            seal_seq_range: (2, 2),
        })
    );

    // 2. Step 3 emergency shedding when `last_group` fits under `b_l0_high` (Step 1 leaves it untouched)
    //    yet `archive + last_group > b_hist` -> Step 3 forces stub AND micro-stub, breaking once <= b_hist!
    let mut step3_meta = FrameMeta::new(FrameId(0), None);
    step3_meta.saved_l0_start_group = TurnGroupId(1);
    let step3_group = vec![make_group(
        1,
        vec![
            make_header(1, SpanRoleKind::User, LineageKey::None, 1_500, 1_000),
            make_header(2, SpanRoleKind::ToolResult, LineageKey::None, 1_500, 1_200),
            make_header(3, SpanRoleKind::ToolResult, LineageKey::None, 1_500, 1_200),
        ],
    )];
    // b_hist = 10_000 -> b_l0_high = 6_000 (last_group = 4_500 <= 6_000 -> Step 1 skips!).
    // Archive = 7_500 -> total = 12_000 > b_hist (10_000):
    //   Pass 1 (forced_stub): seq 1 (-500 -> 11_500), seq 2 (-300 -> 11_200), seq 3 (-300 -> 10_900).
    //   Pass 2 (forced_micro): seq 2 (1200 -> 20, -1180 -> 9_720 <= 10_000 -> breaks before seq 3!).
    let step3_out = reconcile_watermarks_on_commit(
        &mut step3_meta,
        &rules,
        &step3_group,
        |_| ArchiveTokenBreakdown {
            era_tokens: 7_500,
            episode_tokens: 0,
        },
        |_| None,
        10_000,
        &POLICY_CODING_REACT,
    );
    assert!(step3_out.sync_fallback_episode_ranges.is_empty());
    assert!(step3_meta.forced_stub_seqs.contains(&1));
    assert!(step3_meta.forced_stub_seqs.contains(&2));
    assert!(step3_meta.forced_stub_seqs.contains(&3));
    assert!(step3_meta.forced_micro_stub_seqs.contains(&2));
    assert!(!step3_meta.forced_micro_stub_seqs.contains(&3));

    // Also test Step 3 Pass 1 early break when forcing the first span already drops total <= b_hist.
    let mut break1_meta = FrameMeta::new(FrameId(0), None);
    break1_meta.saved_l0_start_group = TurnGroupId(1);
    let break1_group = vec![make_group(
        1,
        vec![
            make_header(1, SpanRoleKind::User, LineageKey::None, 2_000, 500),
            make_header(2, SpanRoleKind::User, LineageKey::None, 2_000, 500),
        ],
    )];
    let break1_out = reconcile_watermarks_on_commit(
        &mut break1_meta,
        &rules,
        &break1_group,
        |_| ArchiveTokenBreakdown {
            era_tokens: 6_500,
            episode_tokens: 0,
        },
        |_| None,
        10_000, // total = 10_500 > 10_000; stubbing seq 1 drops to 9_000 <= 10_000 -> breaks before seq 2!
        &POLICY_CODING_REACT,
    );
    assert!(break1_out.sync_fallback_episode_ranges.is_empty());
    assert!(break1_meta.forced_stub_seqs.contains(&1));
    assert!(!break1_meta.forced_stub_seqs.contains(&2));
}

#[test]
fn ops_sync_fallback_era_rollup_eviction_and_normal_view_projection() {
    let mut store = MemoryLedgerStore::new("tenant-era");
    let conv = "conv-sync-era";
    let root = owner(conv, 0);

    // 1. Append 96 single-span groups (so we can create 5 eras + 16 extra episodes = 96 episodes total,
    //    exercising `load_archive_index`, `ArchiveIndex::breakdown`, `ArchiveIndex::era_end`,
    //    `sync_fallback_era_ranges`, `SealEpisode` era eviction, `SettleColdResume` era eviction,
    //    and `CompileView` Normal mode with ColdArchive + Eras + Episodes + forced-stub reasoning!).
    for g in 1..=96u64 {
        let role_span = if g % 2 == 1 {
            json!({"role": "user", "content_text": format!("Era driver user turn {g}")})
        } else {
            json!({
                "role": "tool_result",
                "tool_call_id": format!("c_{g}"),
                "tool_name": "run_command",
                "is_error": false,
                "content_text": format!("Tool log {g} {}", "r".repeat(900))
            })
        };
        let append = exec_op(
            &mut store,
            "turn.ledger.append_group",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": conv,
                "created_at_ms": 9_000 + g,
                "b_hist_tokens": 200_000,
                "spans": [role_span]
            }),
        );
        assert_eq!(append["turn_group_id"], g);
    }

    // Seal 5 eras worth of episodes (1..=80) with large narratives so archive tokens exceed tight b_archive_cap,
    // plus seal 15 more episodes (81..=95) so sealing #96 makes 16 unrolled episodes!
    let verbose_narrative = "Detailed architectural milestone narrative. ".repeat(40);
    for ep in 1..=95u64 {
        let res = exec_op(
            &mut store,
            "turn.compaction.seal_episode",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": conv,
                "expected_prev_sealed_seq": ep - 1,
                "covered_seq_range": [ep, ep],
                "episode_payload": valid_episode_payload(ep, ep, &format!("Ep {ep}: {verbose_narrative}")),
                "created_at_ms": 10_000 + ep,
                "b_hist_tokens": 200_000
            }),
        );
        assert_eq!(res["episode_id"], ep);
    }
    // Roll episodes 1..=80 into 5 eras (1..=5).
    let verbose_era = "Era macro summary across sixteen episodes. ".repeat(50);
    for era_idx in 0..5u64 {
        let start_ep = era_idx * 16 + 1;
        let end_ep = start_ep + 15;
        let era_res = exec_op(
            &mut store,
            "turn.compaction.seal_era",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": conv,
                "expected_prev_era_covered_ep": era_idx * 16,
                "covered_episode_range": [start_ep, end_ep],
                "era_payload": valid_era_payload(start_ep, end_ep, &format!("Era {}: {verbose_era}", era_idx + 1)),
                "created_at_ms": 11_000 + era_idx,
                "b_hist_tokens": 200_000
            }),
        );
        assert_eq!(era_res["era_id"], era_idx + 1);
    }

    // Add an active unsealed group 97 so `SealEpisode` has non-empty `remaining` groups.
    let g97 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 12_000,
            "b_hist_tokens": 200_000,
            "spans": [
                {"role": "user", "content_text": "Current active user turn"},
                {
                    "role": "assistant",
                    "content_text": format!("Current turn assistant {}", "c".repeat(3_000)),
                    "reasoning_blocks": [{
                        "text": "live reasoning",
                        "signature": "sig_must_load_full_span",
                        "provider_hint": "anthropic"
                    }]
                }
            ]
        }),
    );
    assert_eq!(g97["seq_start"], 97);

    // 2. Seal Episode #96 with tight `b_hist_tokens = 4_096` (b_archive_cap = 614):
    //    - `load_archive_index` reads all 5 eras + 16 unrolled episodes.
    //    - `reconcile_watermarks_on_commit` triggers `sync_fallback_era_ranges` for (81, 96) -> Era #6!
    //    - `SealEpisode` runs `apply_sync_fallbacks` (synthesizing Era #6), runs `evict_excess_eras`
    //      evicting Eras 1..=2 (leaving MIN_ACTIVE_ERAS = 4: Eras 3..=6) and setting `evicted_seq_upto = 32`!
    //    - `reclaim_cold_horizon_span_blobs` automatically reclaims ToolResult blobs in 1..=32!
    let ep96 = exec_op(
        &mut store,
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_sealed_seq": 95,
            "covered_seq_range": [96, 96],
            "episode_payload": valid_episode_payload(96, 96, &format!("Ep 96: {verbose_narrative}")),
            "created_at_ms": 12_001,
            "b_hist_tokens": 4_096
        }),
    );
    assert_eq!(ep96["episode_id"], 96);

    let meta_after = load_meta(&mut store, &root).expect("meta");
    assert_eq!(meta_after.latest_era_id, 6);
    assert_eq!(meta_after.projected_era_id_upto, 6);
    assert!(
        meta_after.evicted_era_upto >= 2,
        "excess eras must be evicted down to MIN_ACTIVE_ERAS"
    );
    assert!(meta_after.evicted_seq_upto >= 32);
    assert_eq!(
        meta_after.reclaimed_blob_seq_upto,
        meta_after.evicted_seq_upto
    );
    // Cold-horizon ToolResult blob at seq=2 was reclaimed automatically, User at seq=1 remains!
    assert!(read_span(&mut store, &root, 1)
        .expect("read seq 1")
        .is_some());
    assert!(read_span(&mut store, &root, 2)
        .expect("read seq 2")
        .is_none());

    // 3. Also force seq=98 (current-turn Assistant) into `forced_stub_seqs` and verify `CompileView`
    //    in `Normal` mode loads its full span (`needs_reasoning == true`) and renders ColdArchive + Eras + Episode!
    //    First seal episode 97? Keep 97..=98 live; add an episode 97 in archive by appending & sealing group 98
    //    NO: let's add a projected episode after Era #6 by sealing seq 97..=98? Better: check Normal view now
    //    with forced_stub_seqs containing 98 -> proves `needs_reasoning` reads full span for seq 98!
    let mut forced_meta = meta_after.clone();
    forced_meta.forced_stub_seqs.insert(98);
    store_meta(&mut store, &root, &forced_meta, 12_005).expect("store meta");

    store.clear_read_log();
    let normal_val = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "mode": "normal",
            "system_prompt": "SYS"
        }),
    );
    let normal_view: CompiledContextView = serde_json::from_value(normal_val).expect("normal view");
    assert!(normal_view.messages.iter().any(|m| matches!(
        m,
        WireMessage::User { content, is_meta: true, .. }
            if content.contains("[ColdArchive eras=1..=") && content.contains("[Era #6 | ep=81..=96")
    )));
    assert!(normal_view.messages.iter().any(|m| matches!(
        m,
        WireMessage::Assistant { reasoning_blocks, .. }
            if reasoning_blocks.len() == 1
                && reasoning_blocks[0].signature.as_deref() == Some("sig_must_load_full_span")
    )));

    // 4. Append + seal one more episode (#97) and run `SettleColdResume` so Normal mode renders
    //    active `[Episode #97]` alongside `[Era #6]` and exercises `SettleColdResume` archive callbacks!
    let ep97 = exec_op(
        &mut store,
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_sealed_seq": 96,
            "covered_seq_range": [97, 98],
            "fallback_deterministic": true,
            "created_at_ms": 12_010,
            "b_hist_tokens": 200_000
        }),
    );
    assert_eq!(ep97["episode_id"], 97);

    let settle_res = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "op": "settle_cold_resume",
            "created_at_ms": 12_011,
            "b_hist_tokens": 4_096
        }),
    );
    assert_eq!(settle_res["projected_sealed_seq"], 98);

    let post_settle_val = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "mode": "normal",
            "system_prompt": "SYS"
        }),
    );
    let post_settle: CompiledContextView = serde_json::from_value(post_settle_val).expect("view");
    assert!(post_settle.messages.iter().any(|m| matches!(
        m,
        WireMessage::User { content, is_meta: true, .. }
            if content.contains("[Era #6 | ep=81..=96") && content.contains("[Episode #97 | seq=97..=98]")
    )));
}

#[test]
fn ops_mirror_subframe_receipt_large_preview_and_edge_payload_guards() {
    let mut store = MemoryLedgerStore::new("tenant-edge");
    let conv = "conv-edge-guards";
    let root = owner(conv, 0);

    // 1. Whitespace-only legacy compaction summary is ignored (no Episode #0).
    store
        .legacy_summaries
        .insert(conv.to_owned(), "   \n\t  ".to_owned());
    let blank_legacy_view = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({"user_id": AUTH_OWNER, "conversation_id": conv, "system_prompt": "sys"}),
    );
    assert_eq!(
        blank_legacy_view["messages"]
            .as_array()
            .expect("msgs")
            .len(),
        1
    );

    // 2. Append a group with images, videos, omitted tool_calls.arguments_json, an oversized-preview
    //    assistant span (l1_preview == None), AND a SubFrameReceipt -> seal episode so
    //    `mirror_episode_archive` exercises SubFrameReceipt ("user") AND the `read_span` fallback!
    let many_calls: Vec<Value> = (0..25)
        .map(|i| {
            json!({
                "id": format!("mc_{i:02}"),
                "name": "edit_file",
                "arguments_json": format!(r#"{{"path":"src/f_{i:02}.rs","body":"{}"}}"#, "q".repeat(200))
            })
        })
        .collect();
    let app = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 13_000,
            "b_hist_tokens": 100_000,
            "spans": [
                {
                    "role": "user",
                    "content_text": "with media",
                    "images": [{"url": "data:image/png;base64,AA=="}],
                    "videos": [{"url": "https://example.invalid/v.mp4"}]
                },
                {
                    "role": "assistant",
                    "content_text": "null args tool call",
                    "tool_calls": [{"id": "c_null", "name": "todo_list"}]
                },
                {
                    "role": "assistant",
                    "content_text": "oversized l1 preview assistant",
                    "tool_calls": many_calls
                },
                {
                    "role": "subframe_receipt",
                    "child_frame_id": 9,
                    "content_text": "subframe 9 completed"
                }
            ]
        }),
    );
    assert_eq!(app["seq_end"], 4);

    // Seal with >16 pinned_decisions, non-string array element, and missing rejected_alternatives
    // to exercise `clip_string_list` bounds & filtering.
    let mut decisions: Vec<Value> = (0..20).map(|i| json!(format!("Decision #{i}"))).collect();
    decisions.insert(0, json!(42)); // non-string element skipped
    let seal = exec_op(
        &mut store,
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 4],
            "episode_payload": {
                "schema_version": "tofu.episode-seal/v1",
                "covered_seq_start": 1,
                "covered_seq_end": 4,
                "objective_narrative": "Covered media, oversized preview, and subframe receipt",
                "pinned_decisions": decisions
            },
            "created_at_ms": 13_001,
            "b_hist_tokens": 100_000
        }),
    );
    assert_eq!(seal["episode_id"], 1);
    assert_eq!(store.archive_mirrors.len(), 1);
    let mirror = store.archive_mirrors.values().next().expect("mirror");
    let mirror_msgs: Vec<Value> =
        serde_json::from_slice(&mirror.messages_json).expect("mirror messages JSON");
    assert!(
        mirror_msgs.is_empty(),
        "episode archive mirror must store empty messages_json [] instead of duplicating spans"
    );
    assert!(mirror.tokens_before > 0);
    assert_eq!(mirror.msgs_before, 4);
    assert_eq!(mirror.msgs_after, 1);
    let mirror_receipt: Value =
        serde_json::from_slice(&mirror.receipt_json).expect("mirror receipt JSON");
    assert_eq!(mirror_receipt["itemCounts"]["archivedSpans"], 4);
    assert_eq!(mirror_receipt["itemCounts"]["userSpans"], 2);
    assert_eq!(mirror_receipt["itemCounts"]["assistantSpans"], 2);

    // 3. SealEpisode with covered_seq_range.1 past existing spans -> InvalidInput.
    let g2 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 13_002,
            "b_hist_tokens": 100_000,
            "spans": [{"role": "user", "content_text": "seq 5"}]
        }),
    );
    assert_eq!(g2["seq_start"], 5);
    let past_end_err = parse_op(
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_sealed_seq": 4,
            "covered_seq_range": [5, 99],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(past_end_err.kind(), io::ErrorKind::InvalidInput);

    // 4. SealEra when stored episode's covered_seq_range.1 > meta.latest_sealed_seq -> StaleCasRejected.
    let mut regressed_meta = load_meta(&mut store, &root).expect("meta");
    regressed_meta.latest_sealed_seq = 1; // episode 1 covers 1..=4 (> 1)
    store_meta(&mut store, &root, &regressed_meta, 13_003).expect("store");
    let ahead_ep_err = parse_op(
        "turn.compaction.seal_era",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "expected_prev_era_covered_ep": 0,
            "covered_episode_range": [1, 1],
            "fallback_deterministic": true,
            "b_hist_tokens": 100_000
        }),
    )
    .execute_on(&mut store)
    .unwrap_err();
    assert_eq!(ahead_ep_err.kind(), io::ErrorKind::WouldBlock);

    // 5. Working-facts migration edge cases:
    //    - non-root frame (frame_id=1) skips migration
    //    - missing "facts" object skips migration
    //    - all-inactive facts skips writing RULE_BOARD_NAMESPACE
    //    - >128 active facts capped at 128
    let non_root_settle = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "frame_id": 1,
            "op": "settle_cold_resume",
            "created_at_ms": 13_010,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(non_root_settle["op"], "settle_cold_resume");

    let conv_no_facts = "conv-wf-no-facts";
    store.working_facts.insert(
        working_facts_digest(AUTH_OWNER, json!("tenant-edge"), conv_no_facts),
        json!({"conversationId": conv_no_facts, "facts": "not-an-object"}),
    );
    let s1 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv_no_facts,
            "op": "settle_cold_resume",
            "created_at_ms": 13_011,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(s1["op"], "settle_cold_resume");
    assert!(load_rules(&mut store, conv_no_facts, FrameId(0))
        .expect("rules")
        .entries
        .is_empty());

    let conv_all_inactive = "conv-wf-inactive";
    store.working_facts.insert(
        working_facts_digest(AUTH_OWNER, json!("tenant-edge"), conv_all_inactive),
        json!({
            "conversationId": conv_all_inactive,
            "facts": {"a": {"active": false, "text": "skip"}}
        }),
    );
    let s2 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv_all_inactive,
            "op": "settle_cold_resume",
            "created_at_ms": 13_012,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(s2["op"], "settle_cold_resume");
    assert!(store
        .read_doc(RULE_BOARD_NAMESPACE, &frame_doc_key(conv_all_inactive, 0))
        .expect("read")
        .is_none());

    let conv_many_facts = "conv-wf-135";
    let mut many_facts_map = Map::new();
    for i in 0..135 {
        many_facts_map.insert(
            format!("fact_{i:03}"),
            json!({"active": true, "text": format!("rule text {i}")}),
        );
    }
    store.working_facts.insert(
        working_facts_digest(AUTH_OWNER, json!("tenant-edge"), conv_many_facts),
        json!({"conversationId": conv_many_facts, "facts": many_facts_map}),
    );
    let s3 = exec_op(
        &mut store,
        "turn.frame.fold",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv_many_facts,
            "op": "settle_cold_resume",
            "created_at_ms": 13_013,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(s3["op"], "settle_cold_resume");
    assert_eq!(
        load_rules(&mut store, conv_many_facts, FrameId(0))
            .expect("rules")
            .entries
            .len(),
        128
    );

    // 6. Additional missing-field parse() and payload validation branches.
    let parse_error_cases: Vec<(&str, Value)> = vec![
        (
            "turn.ledger.append_group",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "b_hist_tokens": 8000}),
        ),
        (
            "turn.ledger.append_group",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "b_hist_tokens": 8000, "spans": [{}]}),
        ),
        (
            "turn.ledger.append_group",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "model_context_limit": 100_000, "fixed_overhead_tokens": u64::from(u32::MAX) + 1, "spans": [{"role": "user"}]}),
        ),
        (
            "turn.ledger.append_group",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "model_context_limit": 100_000, "max_output_tokens": u64::from(u32::MAX) + 1, "spans": [{"role": "user"}]}),
        ),
        (
            "turn.ledger.append_group",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "tool_calls": [{"name": "f"}]}]}),
        ),
        (
            "turn.ledger.append_group",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "b_hist_tokens": 8000, "spans": [{"role": "assistant", "tool_calls": [{"id": "c1"}]}]}),
        ),
        (
            "turn.compaction.load_slice",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "kind": "episode_spans"}),
        ),
        (
            "turn.compaction.seal_episode",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "expected_prev_sealed_seq": 0, "covered_seq_range": ["a", 2], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        ),
        (
            "turn.compaction.seal_episode",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "expected_prev_sealed_seq": 0, "covered_seq_range": [1, "b"], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        ),
        (
            "turn.compaction.seal_era",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "expected_prev_era_covered_ep": 0, "covered_episode_range": [1], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        ),
        (
            "turn.compaction.seal_era",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "expected_prev_era_covered_ep": 0, "covered_episode_range": ["a", 2], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        ),
        (
            "turn.compaction.seal_era",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "expected_prev_era_covered_ep": 0, "covered_episode_range": [1, "b"], "fallback_deterministic": true, "b_hist_tokens": 8000}),
        ),
        (
            "turn.rule_board.mutate",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "op": "set"}),
        ),
        (
            "turn.rule_board.mutate",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv, "key": "k"}),
        ),
        (
            "turn.ledger.recall_span",
            json!({"user_id": AUTH_OWNER, "conversation_id": conv}),
        ),
    ];
    for (op_name, body) in parse_error_cases {
        let err = parse(op_name, &payload_map(body), AUTH_OWNER).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    // Missing required keys inside episode_payload & era_payload.
    let mut store2 = MemoryLedgerStore::new("t2");
    let seed2 = exec_op(
        &mut store2,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": "conv-ep-fields",
            "created_at_ms": 1,
            "b_hist_tokens": 50_000,
            "spans": [{"role": "user", "content_text": "hello"}]
        }),
    );
    assert_eq!(seed2["seq_start"], 1);
    for missing_ep in [
        json!({"schema_version": "tofu.episode-seal/v1", "covered_seq_end": 1, "objective_narrative": "x"}),
        json!({"schema_version": "tofu.episode-seal/v1", "covered_seq_start": 1, "objective_narrative": "x"}),
        json!({"schema_version": "tofu.episode-seal/v1", "covered_seq_start": 1, "covered_seq_end": 1}),
    ] {
        let err = parse_op(
            "turn.compaction.seal_episode",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": "conv-ep-fields",
                "expected_prev_sealed_seq": 0,
                "covered_seq_range": [1, 1],
                "episode_payload": missing_ep,
                "b_hist_tokens": 50_000
            }),
        )
        .execute_on(&mut store2)
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
    let ep_ok = exec_op(
        &mut store2,
        "turn.compaction.seal_episode",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": "conv-ep-fields",
            "expected_prev_sealed_seq": 0,
            "covered_seq_range": [1, 1],
            "fallback_deterministic": true,
            "b_hist_tokens": 50_000
        }),
    );
    assert_eq!(ep_ok["episode_id"], 1);
    for missing_era in [
        json!({"schema_version": "tofu.era-rollup/v1", "covered_episode_end": 1, "macro_summary": "x"}),
        json!({"schema_version": "tofu.era-rollup/v1", "covered_episode_start": 1, "macro_summary": "x"}),
        json!({"schema_version": "tofu.era-rollup/v1", "covered_episode_start": 1, "covered_episode_end": 1}),
    ] {
        let err = parse_op(
            "turn.compaction.seal_era",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": "conv-ep-fields",
                "expected_prev_era_covered_ep": 0,
                "covered_episode_range": [1, 1],
                "era_payload": missing_era,
                "b_hist_tokens": 50_000
            }),
        )
        .execute_on(&mut store2)
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn turn_context_meta_spans_stay_in_the_l0_prefix_for_kv_cache_continuity() {
    let mut store = MemoryLedgerStore::new("tenant-a");
    let conv = "conv-meta-turn-context";

    // Turn 1 appends a `<system_turn_context>` meta span alongside real user/assistant turns.
    let turn1 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 1_000,
            "b_hist_tokens": 50_000,
            "spans": [
                {
                    "role": "user",
                    "is_meta": true,
                    "content_text": "<system_turn_context authority=\"passive_reference_only\">\nTurn1UniqueSecretTokenXYZ\n</system_turn_context>"
                },
                {
                    "role": "user",
                    "content_text": "Please inspect auth.rs"
                },
                {
                    "role": "assistant",
                    "content_text": "Checked auth.rs; token validation looks solid."
                }
            ]
        }),
    );
    assert_eq!(turn1["seq_start"], 1);
    assert_eq!(turn1["seq_end"], 3);
    let turn1_span = read_span(&mut store, &owner(conv, 0), 1)
        .expect("read span 1")
        .expect("span 1 exists");
    assert!(turn1_span.is_meta, "turn context stays a meta span");
    assert_eq!(
        turn1_span.lineage_key,
        LineageKey::None,
        "turn context is ordered prefix history, never deduplicated/tombstoned"
    );
    let before_turn2 = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000
        }),
    );
    let message_key = |m: &Value| -> (String, String, bool) {
        (
            m["kind"].as_str().unwrap_or("").to_owned(),
            m["content"].as_str().unwrap_or("").to_owned(),
            m["is_meta"].as_bool().unwrap_or(false),
        )
    };
    let before_msgs = before_turn2["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let prefix: Vec<(String, String, bool)> = before_msgs.iter().map(message_key).collect();
    assert!(
        prefix.iter().any(|(_, content, is_meta)| {
            *is_meta && content.contains("Turn1UniqueSecretTokenXYZ")
        }),
        "Turn 1 <system_turn_context> must be sent in the ordered prefix: {prefix:?}"
    );

    // Turn 2 appends a fresh `<system_turn_context>` meta span + user message.
    let turn2 = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 2_000,
            "b_hist_tokens": 50_000,
            "spans": [
                {
                    "role": "user",
                    "is_meta": true,
                    "content_text": "<system_turn_context authority=\"passive_reference_only\">\nTurn2FreshContextABC\n</system_turn_context>"
                },
                {
                    "role": "user",
                    "content_text": "Now run the test suite"
                }
            ]
        }),
    );
    assert_eq!(turn2["seq_start"], 4);

    let compiled = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000
        }),
    );
    let rendered = compiled["messages"].to_string();
    let after_msgs = compiled["messages"].as_array().cloned().unwrap_or_default();
    let after_prefix: Vec<(String, String, bool)> = after_msgs
        .iter()
        .take(prefix.len())
        .map(message_key)
        .collect();
    assert_eq!(
        after_prefix, prefix,
        "already sent messages (including Turn 1 <system_turn_context>) must remain byte-identical at Turn 2"
    );
    assert!(
        rendered.contains("Turn1UniqueSecretTokenXYZ"),
        "Turn 1 <system_turn_context> must stay verbatim in the prefix: {rendered}"
    );
    assert!(
        rendered.contains("Turn2FreshContextABC"),
        "latest turn context must be present: {rendered}"
    );
    assert!(
        rendered.contains("Please inspect auth.rs") && rendered.contains("Now run the test suite"),
        "real user turns must remain intact: {rendered}"
    );
}

#[test]
fn legacy_turn_context_tombstones_stay_omitted_after_upgrade_and_new_contexts_stay_verbatim() {
    let mut store = MemoryLedgerStore::new("tenant-a");
    let conv = "conv-legacy-turn-context-upgrade";

    // Turn 1 (seq 1..=3) + Turn 2 (seq 4..=5) written by the current release
    // (new `<system_turn_context>` spans keep `LineageKey::None`).
    exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 1_000,
            "b_hist_tokens": 50_000,
            "spans": [
                {
                    "role": "user",
                    "is_meta": true,
                    "content_text": "<system_turn_context authority=\"passive_reference_only\">\nLEGACY_TURN1_CTX\n</system_turn_context>"
                },
                {"role": "user", "content_text": "u1"},
                {"role": "assistant", "content_text": "a1"}
            ]
        }),
    );
    exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 2_000,
            "b_hist_tokens": 50_000,
            "spans": [
                {
                    "role": "user",
                    "is_meta": true,
                    "content_text": "<system_turn_context authority=\"passive_reference_only\">\nFRESH_TURN2_CTX\n</system_turn_context>"
                },
                {"role": "user", "content_text": "u2"}
            ]
        }),
    );

    // Simulate an upgraded frame persisted by the older release: Turn 1's
    // context span carries legacy `LineageKey::TurnContext` and a persisted
    // pinned tombstone pointing at Turn 2's context (seq 4).
    let legacy_key = span_doc_key(conv, 0, 1);
    let (mut legacy_span, _) = store
        .read_doc(SPAN_NAMESPACE, &legacy_key)
        .expect("read legacy span")
        .expect("legacy span exists");
    legacy_span["lineage_key"] = json!("TurnContext");
    store
        .write_doc(SPAN_NAMESPACE, &legacy_key, &legacy_span, 10)
        .expect("write legacy span");
    // The compile path materializes tombstones from the inline `SpanMeta`
    // projection, so the old release persisted `LineageKey::TurnContext` there too.
    let (mut legacy_meta, _) = store
        .read_doc(SPAN_META_NAMESPACE, &legacy_key)
        .expect("read legacy span meta")
        .expect("legacy span meta exists");
    legacy_meta["lineage_key"] = json!("TurnContext");
    store
        .write_doc(SPAN_META_NAMESPACE, &legacy_key, &legacy_meta, 10)
        .expect("write legacy span meta");
    let root = owner(conv, 0);
    assert_eq!(
        read_span(&mut store, &root, 1)
            .expect("read legacy span")
            .expect("legacy span exists")
            .lineage_key,
        LineageKey::TurnContext,
        "fixture must persist legacy TurnContext lineage in the span record"
    );
    let mut meta = load_meta(&mut store, &root).expect("load meta");
    meta.pinned_tombstones.insert(1, 4);
    store_meta(&mut store, &root, &meta, 11).expect("store legacy meta");

    let message_key = |m: &Value| -> (String, String, bool) {
        (
            m["kind"].as_str().unwrap_or("").to_owned(),
            m["content"].as_str().unwrap_or("").to_owned(),
            m["is_meta"].as_bool().unwrap_or(false),
        )
    };
    let before_turn3 = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000
        }),
    );
    let rendered_before = before_turn3["messages"].to_string();
    assert!(
        !rendered_before.contains("LEGACY_TURN1_CTX"),
        "upgraded legacy Tombstone TurnContext span must stay omitted with 0 bytes: {rendered_before}"
    );
    assert!(
        !rendered_before.contains("[SupersededReceipt seq=1"),
        "legacy Tombstone TurnContext must be omitted, never rendered as a SupersededReceipt: {rendered_before}"
    );
    assert!(
        rendered_before.contains("FRESH_TURN2_CTX"),
        "active Turn 2 context must stay present after upgrade: {rendered_before}"
    );
    let before_msgs = before_turn3["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let prefix: Vec<(String, String, bool)> = before_msgs.iter().map(message_key).collect();
    let expected_before = vec![
        ("system".to_owned(), String::new(), false),
        ("user".to_owned(), "u1".to_owned(), false),
        ("assistant".to_owned(), "a1".to_owned(), false),
        (
            "user".to_owned(),
            "<system_turn_context authority=\"passive_reference_only\">\nFRESH_TURN2_CTX\n</system_turn_context>".to_owned(),
            true,
        ),
        ("user".to_owned(), "u2".to_owned(), false),
    ];
    assert_eq!(
        prefix, expected_before,
        "legacy tombstoned TurnContext seq=1 must compile out entirely (no placeholder receipt), leaving exact [system,u1,a1,meta2,u2]"
    );

    // Upgrade continuation: Turn 3 appends a new context + user; legacy stays
    // omitted, the upgraded Turn 2 prefix stays byte-identical, Turn 3 appends.
    exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "created_at_ms": 3_000,
            "b_hist_tokens": 50_000,
            "spans": [
                {
                    "role": "user",
                    "is_meta": true,
                    "content_text": "<system_turn_context authority=\"passive_reference_only\">\nFRESH_TURN3_CTX\n</system_turn_context>"
                },
                {"role": "user", "content_text": "u3"}
            ]
        }),
    );
    let after_turn3 = exec_op(
        &mut store,
        "turn.ledger.compile_view",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": conv,
            "b_hist_tokens": 50_000
        }),
    );
    let rendered_after = after_turn3["messages"].to_string();
    assert!(
        !rendered_after.contains("[SupersededReceipt seq=1")
            && !rendered_after.contains("[SupersededReceipt seq=4"),
        "legacy tombstone stays omitted and new LineageKey::None context is never tombstoned: {rendered_after}"
    );
    let after_msgs = after_turn3["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        after_msgs.len(),
        expected_before.len() + 2,
        "Turn 3 must append meta3+u3 with nothing inserted for legacy or new turn contexts"
    );
    let after_prefix: Vec<(String, String, bool)> = after_msgs
        .iter()
        .take(prefix.len())
        .map(message_key)
        .collect();
    assert_eq!(
        after_prefix, prefix,
        "upgrade continuation must keep previously compiled prefix byte-identical"
    );
    assert!(
        rendered_after.contains("FRESH_TURN2_CTX") && rendered_after.contains("FRESH_TURN3_CTX"),
        "new contexts must remain verbatim: {rendered_after}"
    );
    assert!(
        !rendered_after.contains("LEGACY_TURN1_CTX"),
        "legacy tombstoned context must remain omitted after new append: {rendered_after}"
    );
    let meta_after = load_meta(&mut store, &root).expect("load meta after");
    assert_eq!(
        meta_after.pinned_tombstones.get(&1),
        Some(&4),
        "legacy persisted tombstone stays intact"
    );
    assert!(
        !meta_after.pinned_tombstones.contains_key(&4)
            && !meta_after.pinned_tombstones.contains_key(&7),
        "new LineageKey::None contexts must never be auto-tombstoned: {:?}",
        meta_after.pinned_tombstones
    );
}

#[test]
fn reconcile_watermarks_decouples_l0_cooling_from_archive_adoption_for_kv_cache_stability() {
    let mut rules = RuleBoard::default();
    assert!(rules.mutate(
        "live_rule",
        Some("must stay unanchored during L0-only cooling".to_owned()),
        10
    ));

    let old_l1_file = LineageKey::FileFullRead {
        normalized_path: "src/already_in_l1.rs".to_owned(),
    };
    let newly_cooled_file = LineageKey::FileFullRead {
        normalized_path: "src/cooled_band.rs".to_owned(),
    };

    // Frame setup with b_hist = 10_000 under POLICY_CODING_REACT:
    //   b_l0_high = 6_000, b_l0_low = 2_500, b_l1_cap = 2_500, b_hard = 8_500.
    // - Group 1 (seq 1) is already in L1 and already staged-sealed (`latest_sealed_seq = 1`, `projected_sealed_seq = 0`).
    // - Group 2 (seq 2) is already in L1 (`< old_l0_start = 3`) and shares `old_l1_file` with Group 5 (L0).
    // - Groups 3 & 4 (seqs 3 & 4) are in L0 and will cool into L1 when Group 5 pushes L0 > 6_000.
    //   Group 3 shares `newly_cooled_file` with Group 5, so cooling `[3, 5)` freezes tombstone for seq 3 ONLY.
    // - After cooling to L1, post_cool_l1 = 100 + 200 + 24 (tombstone) + 200 = 524 <= b_l1_cap (2_500).
    //   Therefore Layer 2 (`projected_sealed_seq`), Layer 3 (`anchored_rule_revision`), and `< old_l0_start`
    //   L1 span (seq 2) MUST remain 100% untouched for KV-cache prefix stability!
    let mut meta = FrameMeta::new(FrameId(0), None);
    meta.saved_l0_start_group = TurnGroupId(3);
    meta.latest_sealed_seq = 1;
    meta.projected_sealed_seq = 0;

    let groups = vec![
        make_group(
            1,
            vec![make_header(
                1,
                SpanRoleKind::User,
                LineageKey::None,
                100,
                100,
            )],
        ),
        make_group(
            2,
            vec![make_header(
                2,
                SpanRoleKind::ToolResult,
                old_l1_file.clone(),
                200,
                200,
            )],
        ),
        make_group(
            3,
            vec![make_header(
                3,
                SpanRoleKind::ToolResult,
                newly_cooled_file.clone(),
                2_500,
                200,
            )],
        ),
        make_group(
            4,
            vec![make_header(
                4,
                SpanRoleKind::User,
                LineageKey::None,
                2_500,
                200,
            )],
        ),
        make_group(
            5,
            vec![
                make_header(5, SpanRoleKind::ToolResult, old_l1_file.clone(), 1_000, 100),
                make_header(6, SpanRoleKind::ToolResult, newly_cooled_file, 1_000, 100),
            ],
        ),
    ];

    let _out1 = reconcile_watermarks_on_commit(
        &mut meta,
        &rules,
        &groups,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        10_000,
        &POLICY_CODING_REACT,
    );

    assert_eq!(
        meta.saved_l0_start_group,
        TurnGroupId(5),
        "L0 tail must cool down to group 5 (2000 <= b_l0_low 2500)"
    );
    assert_eq!(
        meta.projected_sealed_seq, 0,
        "L0-only cooling must NOT advance projected_sealed_seq while L1 <= b_l1_cap"
    );
    assert_eq!(
        meta.anchored_rule_revision, 0,
        "L0-only cooling must NOT bust Layer-3 anchored rules while L1 <= b_l1_cap"
    );
    assert_eq!(
        meta.pinned_tombstones.get(&3),
        Some(&6),
        "newly-cooled band [3, 5) must freeze its superseded file tombstone immediately"
    );
    assert!(
        !meta.pinned_tombstones.contains_key(&2),
        "already-cached L1 span < old_l0_start (seq=2) must NOT be retroactively tombstoned during L0-only cooling"
    );

    // Now add an L1-sized group that pushes post_cool_l1 > b_l1_cap (2_500) while staged archive exists:
    // Archive adoption must run atomically — advancing projected_sealed_seq, anchoring rules, AND
    // freezing full-L1 tombstones (including seq=2)!
    let mut groups_over_l1 = groups;
    groups_over_l1.push(make_group(
        6,
        vec![make_header(
            7,
            SpanRoleKind::User,
            LineageKey::None,
            5_000, // pushes L0 (group 5 + 6 = 7_000) > b_l0_high -> cools group 5
            2_500, // group 5's L1 (200) + existing L1 (524) -> make group 4 heavier below
        )],
    ));
    // Bump group 4's L1 cost so post_cool_l1 > 2_500.
    groups_over_l1[3].spans[0].l1_token_cost = 2_400;

    let _out2 = reconcile_watermarks_on_commit(
        &mut meta,
        &rules,
        &groups_over_l1,
        |_| ArchiveTokenBreakdown::default(),
        |_| None,
        10_000,
        &POLICY_CODING_REACT,
    );
    assert_eq!(
        meta.projected_sealed_seq, 1,
        "once L1 exceeds b_l1_cap with staged archives, projected_sealed_seq must adopt atomically"
    );
    assert_eq!(
        meta.anchored_rule_revision, 1,
        "archive adoption must anchor live rule_board in the same batch"
    );
    assert_eq!(
        meta.pinned_tombstones.get(&2),
        Some(&5),
        "full-L1 tombstoning must run during batched archive adoption"
    );
}

#[test]
fn ops_skips_span_term_writes_when_passive_recall_disabled() {
    let mut store = MemoryLedgerStore::new("tenant-terms");
    let res = exec_op(
        &mut store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": "conv-no-terms-subagent_swarm",
            "created_at_ms": 1_000,
            "b_hist_tokens": 50_000,
            "policy": "subagent_swarm",
            "spans": [
                {"role": "user", "content_text": "Investigate quantum_flux_capacitor 数据库索引"},
                {"role": "assistant", "content_text": "Checking quantum_flux_capacitor implementation"}
            ]
        }),
    );
    assert_eq!(res["seq_end"], 2);
    assert_eq!(
        store.raw_count_in(SPAN_TERM_NAMESPACE),
        0,
        "subagent_swarm disables passive recall and must write zero SPAN_TERM_NAMESPACE rows"
    );

    // Custom policy structs with `enable_passive_recall: false` or `passive_recall_max_bytes: 0`
    // must also skip term-index writes.
    for (label, custom_policy) in [
        (
            "flag_false",
            LoopProjectionPolicy {
                enable_passive_recall: false,
                ..POLICY_CODING_REACT
            },
        ),
        (
            "zero_bytes",
            LoopProjectionPolicy {
                passive_recall_max_bytes: 0,
                ..POLICY_CODING_REACT
            },
        ),
    ] {
        let mut custom_store = MemoryLedgerStore::new("tenant-terms");
        let mut op = parse_op(
            "turn.ledger.append_group",
            json!({
                "user_id": AUTH_OWNER,
                "conversation_id": format!("conv-no-terms-{label}"),
                "created_at_ms": 1_000,
                "b_hist_tokens": 50_000,
                "spans": [
                    {"role": "user", "content_text": "Investigate quantum_flux_capacitor 数据库索引"}
                ]
            }),
        );
        if let LedgerOp::AppendGroup(ref mut req) = op {
            req.policy = custom_policy;
        }
        op.execute_on(&mut custom_store).expect("append group");
        assert_eq!(
            custom_store.raw_count_in(SPAN_TERM_NAMESPACE),
            0,
            "custom policy {label} must write zero SPAN_TERM_NAMESPACE rows"
        );
    }

    // Sanity check: coding_react (passive recall enabled) still indexes terms.
    let mut active_store = MemoryLedgerStore::new("tenant-terms");
    exec_op(
        &mut active_store,
        "turn.ledger.append_group",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": "conv-with-terms",
            "created_at_ms": 1_001,
            "b_hist_tokens": 50_000,
            "policy": "coding_react",
            "spans": [
                {"role": "user", "content_text": "Investigate quantum_flux_capacitor 数据库索引"}
            ]
        }),
    );
    assert!(
        active_store.raw_count_in(SPAN_TERM_NAMESPACE) > 0,
        "coding_react must still populate SPAN_TERM_NAMESPACE"
    );
}

#[test]
fn l1_lineage_unwraps_single_call_ptc_execute_and_rule_board_blocks_stub_poisoning_with_512_char_cjk_budget(
) {
    // 1. Single-call PTC `execute` unwraps inner tool lineage; multi-call & partial reads stay None.
    assert_eq!(
        derive_lineage_key(
            "execute",
            r#"{"calls":[{"name":"read_file","arguments":{"path":"./src/lib.rs"}}]}"#,
            false
        ),
        LineageKey::FileFullRead {
            normalized_path: "src/lib.rs".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key(
            "execute_tools",
            r#"{"calls":[{"name":"git_status","arguments":{"cwd":"./packages/tofu-db"}}]}"#,
            false
        ),
        LineageKey::StatusPoll {
            target_id: "git_status:packages/tofu-db".to_owned()
        }
    );
    assert_eq!(
        derive_lineage_key(
            "execute",
            r#"{"calls":[{"name":"read_file","arguments":{"path":"src/lib.rs","start_line":1,"end_line":20}}]}"#,
            false
        ),
        LineageKey::None
    );
    assert_eq!(
        derive_lineage_key(
            "execute",
            r#"{"calls":[{"name":"read_file","arguments":{"path":"src/a.rs"}},{"name":"read_file","arguments":{"path":"src/b.rs"}}]}"#,
            false
        ),
        LineageKey::None
    );

    // 2. `turn.rule_board.mutate` preserves 300-char Chinese rules (900 bytes > old 256-byte cap),
    //    clips cleanly at 512 chars, and rejects compacted ledger stub artifacts.
    let mut store = MemoryLedgerStore::new("tenant-rules");
    let cjk_300 = "规".repeat(300);
    assert!(cjk_300.len() == 900);
    let ok = exec_op(
        &mut store,
        "turn.rule_board.mutate",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": "conv-rules-cjk",
            "op": "set",
            "key": "cjk_rule",
            "value": cjk_300,
            "updated_by_seq": 1
        }),
    );
    assert_eq!(ok["changed"], true);
    let rules = load_rules(&mut store, "conv-rules-cjk", FrameId(0)).expect("load rules");
    assert_eq!(
        rules.active_snapshot().get("cjk_rule").map(String::as_str),
        Some(cjk_300.as_str()),
        "300-char CJK rule must not be truncated mid-sentence at 256 bytes"
    );

    let cjk_600 = "则".repeat(600);
    exec_op(
        &mut store,
        "turn.rule_board.mutate",
        json!({
            "user_id": AUTH_OWNER,
            "conversation_id": "conv-rules-cjk",
            "op": "set",
            "key": "cjk_clipped",
            "value": cjk_600,
            "updated_by_seq": 2
        }),
    );
    let rules_after = load_rules(&mut store, "conv-rules-cjk", FrameId(0)).expect("load rules");
    assert_eq!(
        rules_after
            .active_snapshot()
            .get("cjk_clipped")
            .expect("clipped")
            .chars()
            .count(),
        512
    );

    for poisoned in [
        "Keep flag ...[L1 ArgStub: seq=10]",
        "Details omitted; recall_span(seq_start=12, seq_end=12)",
        r#"{"_l1_omitted_bytes": 1024}"#,
    ] {
        let err = parse(
            "turn.rule_board.mutate",
            &payload_map(json!({
                "user_id": AUTH_OWNER,
                "conversation_id": "conv-rules-cjk",
                "op": "set",
                "key": "bad_stub_rule",
                "value": poisoned,
                "updated_by_seq": 3
            })),
            AUTH_OWNER,
        )
        .unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "stub-poisoned rule must be rejected: {poisoned}"
        );
    }
}
