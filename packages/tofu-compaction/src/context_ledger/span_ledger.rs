//! Immutable context-ledger records for the unified Rust compaction path.
//!
//! A frame owns an append-only sequence of [`SpanRecord`]s. Sealed history is
//! projected into [`EpisodeBlock`]s (L2) and [`EraBlock`]s (L3); the live
//! Layer 3 rules are [`RuleBoard`] entries. [`FrameMeta`] holds only integer
//! watermarks and frozen render decisions so [`super::context_compiler`] never
//! scans or writes on the read path.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use super::l1_skeleton::{utf8_prefix_by_bytes, RECALL_PAGE_MAX_BYTES};

pub type SeqNo = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FrameId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TurnGroupId(pub u64);

/// One structured reasoning block. Signatures and redacted payloads must
/// survive the L0 verbatim pass exactly as the provider returned them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningBlock {
    pub text: Option<String>,
    pub signature: Option<String>,
    pub redacted_data: Option<String>,
    pub provider_hint: Option<String>,
}

/// Returns `true` when `block` carries an opaque Gemini tool-call continuation
/// signature (`gemini`, `gemini_signature`, or `tool-call-extra:<id>`) that
/// must survive L1 stubbing and cold-resume on assistant tool-call spans so
/// Gemini never falls back to `skip_thought_signature_validator` (which
/// silently forces thinking to 0 tokens on subsequent rounds).
pub fn is_tool_call_signature_block(block: &ReasoningBlock) -> bool {
    match block.provider_hint.as_deref() {
        Some("gemini" | "gemini_signature") => {
            block.signature.as_deref().is_some_and(|s| !s.is_empty())
        }
        Some(hint) if hint.starts_with("tool-call-extra:") => block
            .redacted_data
            .as_deref()
            .is_some_and(|s| !s.is_empty()),
        _ => false,
    }
}

/// Strips verbose thinking prose from a Gemini tool-call signature block when
/// retaining it on an L1/stubbed historical tool-call span, keeping only the
/// opaque continuation signature / per-call `extra_content`.
pub fn strip_to_tool_call_signature(block: &ReasoningBlock) -> Option<ReasoningBlock> {
    if !is_tool_call_signature_block(block) {
        return None;
    }
    Some(ReasoningBlock {
        text: None,
        signature: block.signature.clone(),
        redacted_data: block.redacted_data.clone(),
        provider_hint: block.provider_hint.clone(),
    })
}

/// A tool call keeps both the original L0 argument document and the legal
/// JSON rendering that replaces it once the span enters L1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallSpec {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
    pub arguments_l1_json: String,
}

/// Identity of a resource whose later reads supersede earlier ones.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LineageKey {
    None,
    FileFullRead {
        normalized_path: String,
    },
    DirectorySnapshot {
        normalized_path: String,
    },
    StatusPoll {
        target_id: String,
    },
    /// Legacy marker for per-turn system context (`<system_turn_context>`) spans.
    /// New spans keep [`LineageKey::None`] so an already sent turn context stays
    /// verbatim in the ordered prefix for KV-cache continuity; the variant is
    /// retained only to deserialize earlier persisted span records.
    TurnContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpanRole {
    User,
    Assistant,
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        is_error: bool,
    },
    SubFrameReceipt {
        child_frame: FrameId,
    },
}

/// The immutable raw ledger record. `content_text` is never edited in place;
/// every derived rendering is stored beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub owner_user_id: u64,
    pub seq_no: SeqNo,
    pub frame_id: FrameId,
    pub turn_group_id: TurnGroupId,
    pub role: SpanRole,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_meta: bool,
    pub reasoning_blocks: Vec<ReasoningBlock>,
    pub content_text: String,
    /// Optional byte length of the original `content_text`, populated when
    /// `compile_view` materializes an L1/Tombstone/MicroReceipt span from
    /// inline `SpanMeta` without reading its blob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_bytes: Option<u32>,
    /// Optional multimodal user attachments preserved while the span is L0
    /// verbatim and dropped once the span degrades to L1/Tombstone/MicroReceipt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub videos: Vec<serde_json::Value>,
    /// Optional passive inverted-index evidence bound to one `User` span.
    /// It is rendered only while the span is L0 verbatim and dropped on L1.
    pub l0_recalled_attachment: Option<String>,
    pub content_sha256: [u8; 32],
    pub tool_calls: Vec<ToolCallSpec>,
    pub lineage_key: LineageKey,
    pub raw_token_cost: u32,
    pub l1_stub_text: String,
    pub l1_token_cost: u32,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveOrigin {
    AsyncModelSummary,
    DeterministicFallback,
}

fn de_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + serde::Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeBlock {
    pub episode_id: u64,
    pub frame_id: FrameId,
    pub covered_seq_range: (SeqNo, SeqNo),
    #[serde(default, deserialize_with = "de_null_default")]
    pub objective_narrative: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub pinned_decisions: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub rejected_alternatives: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub touched_files_and_symbols: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub unresolved_threads: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub anchor_terms: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub token_cost: u32,
    pub origin: ArchiveOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraBlock {
    pub era_id: u64,
    pub frame_id: FrameId,
    pub covered_episode_range: (u64, u64),
    pub covered_seq_range: (SeqNo, SeqNo),
    #[serde(default, deserialize_with = "de_null_default")]
    pub macro_summary: String,
    #[serde(default, deserialize_with = "de_null_default")]
    pub global_milestones: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub anchor_terms: Vec<String>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub token_cost: u32,
    pub origin: ArchiveOrigin,
}

/// One Layer 3 long-term rule. Only the main conversation model mutates it,
/// through the `rule_board` tool; background archival never does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEntry {
    pub key: String,
    pub active_value: Option<String>,
    pub updated_at_revision: u64,
    pub updated_by_seq: SeqNo,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleBoard {
    pub revision: u64,
    pub entries: BTreeMap<String, RuleEntry>,
}

impl RuleBoard {
    /// Active `key -> value` map. This is the whole-map copy a sweep stores in
    /// `FrameMeta::anchored_rules_snapshot`; compile never derives it itself.
    pub fn active_snapshot(&self) -> BTreeMap<String, String> {
        let mut snapshot = BTreeMap::new();
        for (key, entry) in &self.entries {
            if let Some(value) = &entry.active_value {
                snapshot.insert(key.clone(), value.clone());
            }
        }
        snapshot
    }

    /// Applies one set/remove mutation and bumps the revision when the board
    /// actually changed. A no-op keeps the revision stable so cached views
    /// are not invalidated.
    pub fn mutate(&mut self, key: &str, value: Option<String>, seq_no: SeqNo) -> bool {
        let next_value = value.filter(|value| !value.is_empty());
        if let Some(existing) = self.entries.get(key) {
            if existing.active_value == next_value {
                return false;
            }
        } else if next_value.is_none() {
            return false;
        }
        self.revision = self.revision.saturating_add(1);
        match next_value {
            Some(value) => {
                self.entries.insert(
                    key.to_owned(),
                    RuleEntry {
                        key: key.to_owned(),
                        active_value: Some(value),
                        updated_at_revision: self.revision,
                        updated_by_seq: seq_no,
                    },
                );
            }
            None => {
                self.entries.remove(key);
            }
        }
        true
    }
}

/// Write-time frame state. Every field is an integer, a frozen map/set, or a
/// rules anchor, so compiling a view is a pure read.
fn default_l0_start_group() -> TurnGroupId {
    TurnGroupId(1)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub frame_id: FrameId,
    #[serde(default)]
    pub parent_frame: Option<FrameId>,
    #[serde(default = "default_l0_start_group")]
    pub saved_l0_start_group: TurnGroupId,
    #[serde(default, deserialize_with = "de_null_default")]
    pub latest_sealed_seq: SeqNo,
    #[serde(default, deserialize_with = "de_null_default")]
    pub projected_sealed_seq: SeqNo,
    #[serde(default, deserialize_with = "de_null_default")]
    pub latest_episode_id: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub latest_era_id: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub latest_era_covered_ep: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub projected_era_id_upto: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub projected_era_covered_ep: u64,
    /// L3 cold-archive pointer: eras up to this id left the active view.
    #[serde(default, deserialize_with = "de_null_default")]
    pub evicted_era_upto: u64,
    #[serde(default, deserialize_with = "de_null_default")]
    pub evicted_seq_upto: SeqNo,
    /// Highest `seq_no` whose heavy cold-horizon raw `SPAN_NAMESPACE` blobs
    /// (`ToolResult` / `Assistant` with inline `SpanL1Preview`) were reclaimed
    /// after sliding past `evicted_seq_upto`.
    #[serde(default, deserialize_with = "de_null_default")]
    pub reclaimed_blob_seq_upto: SeqNo,
    /// Layer 3 rule revision anchored by the last sweep. It trails
    /// `RuleBoard::revision` until the next sweep.
    #[serde(default, deserialize_with = "de_null_default")]
    pub anchored_rule_revision: u64,
    /// Long-term rules frozen at the last sweep or cold-resume settlement.
    /// Compile mode `Normal` reads only this map, so a live `rule_board`
    /// mutation between sweeps can never change the Layer 3 bytes (or its
    /// cache prefix). A sweep refreshes it with a whole-map copy.
    #[serde(default, deserialize_with = "de_null_default")]
    pub anchored_rules_snapshot: BTreeMap<String, String>,
    /// `old_seq -> first_superseding_newer_seq`. Frozen once with
    /// `or_insert`; a later re-read must never rewrite the target.
    #[serde(default, deserialize_with = "de_null_default")]
    pub pinned_tombstones: BTreeMap<SeqNo, SeqNo>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub forced_stub_seqs: BTreeSet<SeqNo>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub forced_micro_stub_seqs: BTreeSet<SeqNo>,
    #[serde(default, deserialize_with = "de_null_default")]
    pub last_reconciled_b_hist: u32,
}

impl FrameMeta {
    pub fn new(frame_id: FrameId, parent_frame: Option<FrameId>) -> Self {
        Self {
            frame_id,
            parent_frame,
            saved_l0_start_group: TurnGroupId(1),
            latest_sealed_seq: 0,
            projected_sealed_seq: 0,
            latest_episode_id: 0,
            latest_era_id: 0,
            latest_era_covered_ep: 0,
            projected_era_id_upto: 0,
            projected_era_covered_ep: 0,
            evicted_era_upto: 0,
            evicted_seq_upto: 0,
            reclaimed_blob_seq_upto: 0,
            anchored_rule_revision: 0,
            anchored_rules_snapshot: BTreeMap::new(),
            pinned_tombstones: BTreeMap::new(),
            forced_stub_seqs: BTreeSet::new(),
            forced_micro_stub_seqs: BTreeSet::new(),
            last_reconciled_b_hist: 0,
        }
    }
}

/// Server-side lossless paging and in-page keyword window search for
/// `turn.ledger.recall_span`.
pub fn render_recall_span_page(
    spans: &[SpanRecord],
    byte_offset: usize,
    keyword_filter: Option<&str>,
) -> String {
    let mut full = String::with_capacity(4096);
    for span in spans {
        let _ = std::fmt::Write::write_fmt(
            &mut full,
            format_args!(
                "=== [Span seq={} frame={} role={:?}] ===\n",
                span.seq_no, span.frame_id.0, span.role
            ),
        );
        for call in &span.tool_calls {
            let _ = std::fmt::Write::write_fmt(
                &mut full,
                format_args!(
                    "ToolCall id={} name={} args={}\n",
                    call.id, call.name, call.arguments_json
                ),
            );
        }
        full.push_str(&span.content_text);
        if !span.content_text.ends_with('\n') {
            full.push('\n');
        }
    }

    if let Some(keyword) = keyword_filter
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let keyword_lower = keyword.to_ascii_lowercase();
        let lines: Vec<&str> = full.lines().collect();
        let mut matched = String::with_capacity(2048);
        let mut last_printed = 0usize;
        for (index, line) in lines.iter().enumerate() {
            if !line.to_ascii_lowercase().contains(&keyword_lower) {
                continue;
            }
            let start = index.saturating_sub(2).max(last_printed);
            let end = (index + 3).min(lines.len().saturating_sub(1));
            for (line_index, item) in lines.iter().enumerate().take(end + 1).skip(start) {
                let row = format!("L{}: {item}\n", line_index + 1);
                if matched.len() + row.len() > RECALL_PAGE_MAX_BYTES {
                    matched.push_str("[Keyword match output capped at 16KiB]");
                    return matched;
                }
                matched.push_str(&row);
            }
            matched.push_str("---\n");
            last_printed = end + 1;
        }
        if matched.is_empty() {
            return format!(
                "[No lines matched keyword_filter={keyword:?}; total_bytes={}]",
                full.len()
            );
        }
        return matched;
    }

    if byte_offset >= full.len() {
        return format!(
            "[EOF: byte_offset={byte_offset} >= total_bytes={}]",
            full.len()
        );
    }
    let mut start = byte_offset;
    while start < full.len() && !full.is_char_boundary(start) {
        start += 1;
    }
    let page = utf8_prefix_by_bytes(&full[start..], RECALL_PAGE_MAX_BYTES);
    let next_offset = start + page.len();
    if next_offset < full.len() {
        format!(
            "{page}\n[Page bytes {start}..{next_offset} of {} | call recall_span(..., byte_offset={next_offset}) for next page]",
            full.len()
        )
    } else {
        format!(
            "{page}\n[EOF: bytes {start}..{next_offset} of {}]",
            full.len()
        )
    }
}

/// One structured span of a `turn.compaction.load_slice`
/// (`kind = "episode_spans"`) response. Tool-only assistant rounds keep
/// `content_text == ""`, so the tool name and L1 argument document are the
/// only evidence the background summarizer can see; both are carried
/// explicitly.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompactionSpanSliceItem {
    pub seq_no: SeqNo,
    pub role_tag: String,
    pub tool_name: Option<String>,
    pub is_error: bool,
    pub l1_stub_text: String,
    /// `(tool_name, arguments_l1_json)` pairs of this span.
    pub tool_calls_l1: Vec<(String, String)>,
}

/// A slice cut on complete `TurnGroup` boundaries. `actual_seq_end` is the
/// right edge the background worker must summarize and seal; a truncated
/// slice can never silently drop the tail of a group while claiming the whole
/// requested range.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EpisodeSpanSliceResult {
    pub items: Vec<CompactionSpanSliceItem>,
    pub actual_seq_end: SeqNo,
    pub truncated: bool,
}

/// Builds the bounded, group-aligned episode slice used by
/// `turn.compaction.load_slice`. At least one complete group is always
/// returned when the input is non-empty so an asynchronous compactor makes
/// monotonic progress even when a single group exceeds the byte bound.
pub fn build_episode_span_slice(
    spans: &[SpanRecord],
    max_total_bytes: usize,
) -> EpisodeSpanSliceResult {
    let mut used = 0usize;
    let mut items = Vec::with_capacity(spans.len());
    let mut truncated = false;

    let mut index = 0usize;
    while index < spans.len() {
        let group_id = spans[index].turn_group_id;
        let group_start = index;
        while index < spans.len() && spans[index].turn_group_id == group_id {
            index += 1;
        }
        let mut group_items = Vec::with_capacity(index - group_start);
        let mut group_bytes = 0usize;
        for span in &spans[group_start..index] {
            let (role_tag, tool_name, is_error) = match &span.role {
                SpanRole::User => ("user", None, false),
                SpanRole::Assistant => ("assistant", None, false),
                SpanRole::ToolResult {
                    tool_name,
                    is_error,
                    ..
                } => ("tool_result", Some(tool_name.clone()), *is_error),
                SpanRole::SubFrameReceipt { .. } => ("subframe_receipt", None, false),
            };
            let stub = utf8_prefix_by_bytes(&span.l1_stub_text, 4096).to_owned();
            let calls_l1: Vec<(String, String)> = span
                .tool_calls
                .iter()
                .map(|call| {
                    (
                        call.name.clone(),
                        utf8_prefix_by_bytes(&call.arguments_l1_json, 1024).to_owned(),
                    )
                })
                .collect();
            group_bytes = group_bytes
                .saturating_add(stub.len())
                .saturating_add(
                    calls_l1
                        .iter()
                        .map(|(name, args)| name.len() + args.len())
                        .sum::<usize>(),
                )
                .saturating_add(32);
            group_items.push(CompactionSpanSliceItem {
                seq_no: span.seq_no,
                role_tag: role_tag.to_owned(),
                tool_name,
                is_error,
                l1_stub_text: stub,
                tool_calls_l1: calls_l1,
            });
        }
        if !items.is_empty() && used.saturating_add(group_bytes) > max_total_bytes {
            truncated = true;
            break;
        }
        used = used.saturating_add(group_bytes);
        items.extend(group_items);
    }

    let actual_seq_end = items.last().map(|item| item.seq_no).unwrap_or(0);
    EpisodeSpanSliceResult {
        items,
        actual_seq_end,
        truncated,
    }
}

#[cfg(test)]
mod compaction_slice_tests {
    use super::super::l1_skeleton::calibrated_token_count;
    use super::*;

    fn span(seq: SeqNo, group: u64, role: SpanRole, text: &str) -> SpanRecord {
        let cost = calibrated_token_count(text);
        SpanRecord {
            owner_user_id: 11,
            seq_no: seq,
            frame_id: FrameId(0),
            turn_group_id: TurnGroupId(group),
            role,
            is_meta: false,
            reasoning_blocks: Vec::new(),
            content_text: text.to_owned(),
            content_bytes: None,
            images: Vec::new(),
            videos: Vec::new(),
            l0_recalled_attachment: None,
            content_sha256: [0; 32],
            tool_calls: Vec::new(),
            lineage_key: LineageKey::None,
            raw_token_cost: cost,
            l1_stub_text: text.to_owned(),
            l1_token_cost: cost,
            created_at_ms: 1,
        }
    }

    #[test]
    fn a_tool_only_assistant_step_is_never_blind() {
        let mut assistant = span(1, 1, SpanRole::Assistant, "");
        assistant.tool_calls = vec![ToolCallSpec {
            id: "call-1".into(),
            name: "write_file".into(),
            arguments_json: r#"{"path":"packages/tofu-db/src/embed_ffi.rs","content":"x"}"#.into(),
            arguments_l1_json: r#"{"path":"packages/tofu-db/src/embed_ffi.rs"}"#.into(),
        }];
        let slice = build_episode_span_slice(&[assistant], 65_536);
        assert_eq!(slice.items.len(), 1);
        assert_eq!(slice.items[0].tool_calls_l1[0].0, "write_file");
        assert!(slice.items[0].tool_calls_l1[0]
            .1
            .contains("packages/tofu-db/src/embed_ffi.rs"));
    }

    #[test]
    fn a_truncated_slice_ends_on_the_previous_complete_group() {
        let mut spans = Vec::new();
        for group in 1..=4 {
            for offset in 0..2 {
                let seq = (group - 1) * 2 + offset + 1;
                spans.push(span(seq, group, SpanRole::User, &"x".repeat(400)));
            }
        }
        let slice = build_episode_span_slice(&spans, 900);
        assert!(slice.truncated);
        assert_eq!(slice.actual_seq_end % 2, 0);
        assert!(slice.items.len() < spans.len());
        let group = slice.actual_seq_end / 2;
        assert!(slice.items.iter().all(|item| item.seq_no <= group * 2));
    }
}
