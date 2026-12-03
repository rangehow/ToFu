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
    FileFullRead { normalized_path: String },
    DirectorySnapshot { normalized_path: String },
    StatusPoll { target_id: String },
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub owner_user_id: u64,
    pub seq_no: SeqNo,
    pub frame_id: FrameId,
    pub turn_group_id: TurnGroupId,
    pub role: SpanRole,
    pub reasoning_blocks: Vec<ReasoningBlock>,
    pub content_text: String,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeBlock {
    pub episode_id: u64,
    pub frame_id: FrameId,
    pub covered_seq_range: (SeqNo, SeqNo),
    pub objective_narrative: String,
    pub pinned_decisions: Vec<String>,
    pub rejected_alternatives: Vec<String>,
    pub touched_files_and_symbols: Vec<String>,
    pub unresolved_threads: Vec<String>,
    pub anchor_terms: Vec<String>,
    pub token_cost: u32,
    pub origin: ArchiveOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraBlock {
    pub era_id: u64,
    pub frame_id: FrameId,
    pub covered_episode_range: (u64, u64),
    pub covered_seq_range: (SeqNo, SeqNo),
    pub macro_summary: String,
    pub global_milestones: Vec<String>,
    pub anchor_terms: Vec<String>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub frame_id: FrameId,
    pub parent_frame: Option<FrameId>,
    pub saved_l0_start_group: TurnGroupId,
    pub latest_sealed_seq: SeqNo,
    pub projected_sealed_seq: SeqNo,
    pub latest_episode_id: u64,
    pub latest_era_id: u64,
    pub latest_era_covered_ep: u64,
    pub projected_era_id_upto: u64,
    pub projected_era_covered_ep: u64,
    /// L3 cold-archive pointer: eras up to this id left the active view.
    pub evicted_era_upto: u64,
    pub evicted_seq_upto: SeqNo,
    /// Layer 3 rule revision anchored by the last sweep. It trails
    /// `RuleBoard::revision` until the next sweep.
    pub anchored_rule_revision: u64,
    /// `old_seq -> first_superseding_newer_seq`. Frozen once with
    /// `or_insert`; a later re-read must never rewrite the target.
    pub pinned_tombstones: BTreeMap<SeqNo, SeqNo>,
    pub forced_stub_seqs: BTreeSet<SeqNo>,
    pub forced_micro_stub_seqs: BTreeSet<SeqNo>,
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
            anchored_rule_revision: 0,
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
