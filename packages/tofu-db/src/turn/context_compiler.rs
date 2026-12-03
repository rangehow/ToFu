//! Pure read-side compiler for the four-layer model view.
//!
//! Layer 1 is the system prompt, Layer 2 the append-only archive (cold marker,
//! eras, episodes), Layer 3 the anchored rule board, and Layer 4 the live
//! stream (L1 skeletons/tombstones followed by the L0 verbatim tail). The
//! function performs no I/O and never mutates the ledger.

use serde::{Deserialize, Serialize};

use super::reconcile_watermarks::{resolve_span_render_mode, SpanRenderMode};
use super::span_ledger::{
    EpisodeBlock, EraBlock, FrameMeta, ReasoningBlock, RuleBoard, SpanRecord, SpanRole,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMessage {
    System {
        content: String,
        cache_breakpoint: bool,
    },
    User {
        content: String,
        is_meta: bool,
        cache_breakpoint: bool,
    },
    Assistant {
        reasoning_blocks: Vec<ReasoningBlock>,
        content: String,
        tool_calls: Vec<WireToolCall>,
        cache_breakpoint: bool,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        content: String,
        is_error: bool,
        cache_breakpoint: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledContextView {
    pub messages: Vec<WireMessage>,
}

impl CompiledContextView {
    pub fn cache_breakpoint_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|message| match message {
                WireMessage::System {
                    cache_breakpoint, ..
                }
                | WireMessage::User {
                    cache_breakpoint, ..
                }
                | WireMessage::Assistant {
                    cache_breakpoint, ..
                }
                | WireMessage::ToolResult {
                    cache_breakpoint, ..
                } => *cache_breakpoint,
            })
            .count()
    }
}

fn mark_last_breakpoint(messages: &mut [WireMessage]) {
    if let Some(last) = messages.last_mut() {
        match last {
            WireMessage::System {
                cache_breakpoint, ..
            }
            | WireMessage::User {
                cache_breakpoint, ..
            }
            | WireMessage::Assistant {
                cache_breakpoint, ..
            }
            | WireMessage::ToolResult {
                cache_breakpoint, ..
            } => *cache_breakpoint = true,
        }
    }
}

/// Compiles the deterministic model-visible view. The function is pure: all
/// watermarks, frozen tombstones and staged archive blocks arrive as inputs.
pub fn compile_view_readonly(
    system_prompt: &str,
    meta: &FrameMeta,
    rule_board: &RuleBoard,
    active_eras: &[EraBlock],
    active_episodes: &[EpisodeBlock],
    active_spans: &[SpanRecord],
) -> CompiledContextView {
    let mut messages = Vec::with_capacity(active_spans.len() + 4);

    // Layer 1: system prompt (breakpoint 1).
    messages.push(WireMessage::System {
        content: system_prompt.to_owned(),
        cache_breakpoint: true,
    });

    // Layer 2: append-only archive (cold marker + L3 eras + L2 episodes).
    if meta.evicted_era_upto > 0 || !active_eras.is_empty() || !active_episodes.is_empty() {
        let mut archive_buf = String::with_capacity(4096);
        archive_buf.push_str("<archived_conversation_ledger>\n");
        if meta.evicted_era_upto > 0 {
            let _ = std::fmt::Write::write_fmt(
                &mut archive_buf,
                format_args!(
                    "[ColdArchive eras=1..={} | seq=1..={} swapped to local Tofu-DB disk; searchable automatically or via recall_span]\n",
                    meta.evicted_era_upto, meta.evicted_seq_upto
                ),
            );
        }
        for era in active_eras {
            let _ = std::fmt::Write::write_fmt(
                &mut archive_buf,
                format_args!(
                    "[Era #{} | ep={}..={} | seq={}..={}] {}\n",
                    era.era_id,
                    era.covered_episode_range.0,
                    era.covered_episode_range.1,
                    era.covered_seq_range.0,
                    era.covered_seq_range.1,
                    era.macro_summary
                ),
            );
        }
        for episode in active_episodes {
            let _ = std::fmt::Write::write_fmt(
                &mut archive_buf,
                format_args!(
                    "[Episode #{} | seq={}..={}] {}\n",
                    episode.episode_id,
                    episode.covered_seq_range.0,
                    episode.covered_seq_range.1,
                    episode.objective_narrative
                ),
            );
            if !episode.pinned_decisions.is_empty() {
                let _ = std::fmt::Write::write_fmt(
                    &mut archive_buf,
                    format_args!("  Decisions: {}\n", episode.pinned_decisions.join(" | ")),
                );
            }
            if !episode.unresolved_threads.is_empty() {
                let _ = std::fmt::Write::write_fmt(
                    &mut archive_buf,
                    format_args!("  Open: {}\n", episode.unresolved_threads.join(" | ")),
                );
            }
        }
        archive_buf.push_str("</archived_conversation_ledger>");

        messages.push(WireMessage::User {
            content: archive_buf,
            is_meta: true,
            cache_breakpoint: true,
        });
    }

    // Layer 3: anchored rules, after the archive and before the live stream.
    let mut rules_buf = String::new();
    for (key, entry) in &rule_board.entries {
        if entry.updated_at_revision <= meta.anchored_rule_revision {
            if let Some(value) = &entry.active_value {
                let _ =
                    std::fmt::Write::write_fmt(&mut rules_buf, format_args!("- {key} = {value}\n"));
            }
        }
    }
    if !rules_buf.is_empty() {
        messages.push(WireMessage::User {
            content: format!("<long_term_rules>\n{rules_buf}</long_term_rules>"),
            is_meta: true,
            cache_breakpoint: false,
        });
    }

    // Layer 4: L1 skeletons/tombstones followed by the L0 verbatim stream.
    let last_l1_seq = active_spans
        .iter()
        .rfind(|span| span.turn_group_id < meta.saved_l0_start_group)
        .map(|span| span.seq_no);

    for span in active_spans {
        let mode = resolve_span_render_mode(meta, span.turn_group_id, span.seq_no);
        let is_verbatim = mode == SpanRenderMode::L0Verbatim;

        let rendered_body = match mode {
            SpanRenderMode::L0Verbatim => match &span.l0_recalled_attachment {
                Some(attachment) if !attachment.is_empty() => {
                    format!("{}\n\n{attachment}", span.content_text)
                }
                _ => span.content_text.clone(),
            },
            SpanRenderMode::L1Stub => span.l1_stub_text.clone(),
            SpanRenderMode::Tombstone { newer_seq } => format!(
                "[SupersededReceipt seq={}: identical resource re-read/updated at seq={newer_seq}]",
                span.seq_no
            ),
            SpanRenderMode::MicroReceipt => format!(
                "[MicroReceipt seq={} bytes={} -- call recall_span(seq_start={}, seq_end={})]",
                span.seq_no,
                span.content_text.len(),
                span.seq_no,
                span.seq_no
            ),
        };

        let is_l1_end = Some(span.seq_no) == last_l1_seq;

        match &span.role {
            SpanRole::User => messages.push(WireMessage::User {
                content: rendered_body,
                is_meta: false,
                cache_breakpoint: is_l1_end,
            }),
            SpanRole::SubFrameReceipt { child_frame } => messages.push(WireMessage::User {
                content: format!(
                    "[SubFrameReceipt child_frame={}] {rendered_body}",
                    child_frame.0
                ),
                is_meta: true,
                cache_breakpoint: is_l1_end,
            }),
            SpanRole::Assistant => {
                let wire_reasoning = if is_verbatim {
                    span.reasoning_blocks.clone()
                } else {
                    Vec::new()
                };
                let wire_calls = span
                    .tool_calls
                    .iter()
                    .map(|call| WireToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments_json: if is_verbatim {
                            call.arguments_json.clone()
                        } else {
                            call.arguments_l1_json.clone()
                        },
                    })
                    .collect();

                messages.push(WireMessage::Assistant {
                    reasoning_blocks: wire_reasoning,
                    content: rendered_body,
                    tool_calls: wire_calls,
                    cache_breakpoint: is_l1_end,
                });
            }
            SpanRole::ToolResult {
                tool_call_id,
                tool_name,
                is_error,
            } => {
                messages.push(WireMessage::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    content: rendered_body,
                    is_error: *is_error,
                    cache_breakpoint: is_l1_end,
                });
            }
        }
    }

    // Breakpoint 4: the end of the committed view.
    mark_last_breakpoint(&mut messages);
    CompiledContextView { messages }
}
