//! Production context composition, token budget estimation, L1 tool-result
//! artifact offloading, and automatic L2 summary compaction driver for
//! `tofu-engine serve`.
//!
//! Composes the pure policy in [`super::compaction`] with:
//! - Deterministic CJK/ASCII calibrated token estimation matching
//!   `packages/tofu-compaction/src/tokens.rs`,
//! - L1 large tool-result offloading to owner-scoped durable artifacts
//!   (`subagent_artifact_v1` in `tofu-db`), keeping a bounded head+tail preview
//!   with exact `artifact_id` pointer and emitting contracted `tool_compacted`
//!   events,
//! - L2 detached summary compaction (`compaction` -> provider summary ->
//!   `summary_verdict` -> durable archive -> `PendingAdoption::commit` ->
//!   `compaction_done`) preserving protocol-valid tool boundaries and the active
//!   checklist, never silently head-truncating an overfull prompt.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_compaction::anchor::{objective_anchor_index, MAX_PRESERVE_TURNS};
use tofu_compaction::history::{
    collect_history_entries, make_history_carrier, USER_VERBATIM_BUDGET_TOKENS,
    USER_VERBATIM_MAX_MESSAGES,
};
use tofu_compaction::manual::{manual_preserve_budget, raw_turn_boundary_from_costs};

use super::cancel::CancelToken;
use super::compaction::{
    admit, admit_after_compaction, restore_checklist, summary_verdict, Admission, AdmissionBudget,
    ChecklistSnapshot, CompactionCandidate, CompactionResult, PromptMeasurement, Refusal,
    SummaryFailure,
};
use super::ports::{DurableStore, ProviderPort, ProviderRequest};
use super::types::{Message, ProviderOutcome, Role};

/// Default inline character limit before a tool result is offloaded to an artifact.
pub const DEFAULT_MAX_INLINE_TOOL_CHARS: usize = 24_000;
/// Head & tail characters retained in-context after offloading a large tool output.
const OFFLOAD_HEAD_CHARS: usize = 1_500;
const OFFLOAD_TAIL_CHARS: usize = 800;
/// L1 preview char cap when projecting older tool results during compaction planning.
const L1_OLD_TOOL_PREVIEW_CHARS: usize = 1_200;

/// Port for durably offloading oversized tool results to owner-scoped artifacts.
pub trait ArtifactOffloadPort: Send + Sync {
    fn offload_tool_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<String, String>;
}

/// Metadata emitted when an oversized tool output was offloaded to an artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOffloadNotice {
    pub artifact_id: String,
    pub original_chars: usize,
    pub compacted_chars: usize,
    pub compacted_tokens: u64,
    pub preview: String,
}

/// Configuration enabling automatic context budget enforcement and compaction
/// inside [`super::session::run`].
#[derive(Debug, Clone)]
pub struct ContextBudgetConfig {
    pub conversation_id: String,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub tool_schema_tokens: u64,
    pub max_inline_tool_chars: usize,
    pub checklist: Option<ChecklistSnapshot>,
    /// True for long-running dispatch coordinators (`GlobalRouterL0`,
    /// `ProjectCoordinatorL1`) so the 180K history cap guard stays active even
    /// on 1M-window models.
    pub is_dispatch_coordinator: bool,
}

impl ContextBudgetConfig {
    pub fn new(
        conversation_id: impl Into<String>,
        context_window: u64,
        max_output_tokens: u64,
    ) -> Self {
        Self {
            conversation_id: conversation_id.into(),
            context_window,
            max_output_tokens,
            tool_schema_tokens: 0,
            max_inline_tool_chars: DEFAULT_MAX_INLINE_TOOL_CHARS,
            checklist: None,
            is_dispatch_coordinator: false,
        }
    }

    pub fn admission_budget(&self) -> AdmissionBudget {
        AdmissionBudget::resolve_with_cost_guards(
            self.context_window,
            self.max_output_tokens,
            self.is_dispatch_coordinator,
        )
    }
}

/// A previously fenced working-view request and its zero-cost summary exchange.
pub struct ScheduledSummary<'a> {
    pub budget: ContextBudgetConfig,
    pub provider: &'a dyn ProviderPort,
    pub request_id: String,
    pub attempt_id: &'a str,
}

pub trait ScheduledSummarySource: Send + Sync {
    fn claim(&self) -> Option<ScheduledSummary<'_>>;
    fn begin_reply_retry(&self, _messages: &[std::sync::Arc<Message>]) {}
    fn end_reply_retry(&self) {}
}

/// Calibrated fast token estimator (CJK ~1.5 tokens/char, ASCII ~0.25 tokens/char).
pub fn estimate_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let ascii_tok = ascii_chars.div_ceil(4);
    let non_ascii_tok = (non_ascii_chars * 3).div_ceil(2);
    (ascii_tok + non_ascii_tok).max(1)
}

/// Estimate tokens of one engine [`Message`] including role & tool-call framing overhead.
pub fn estimate_message_tokens(msg: &Message) -> u64 {
    let mut total = 4 + estimate_text_tokens(&msg.content);
    for call in &msg.tool_calls {
        total += 8 + estimate_text_tokens(&call.name) + estimate_text_tokens(&call.arguments);
    }
    if let Some(ref id) = msg.tool_call_id {
        total += 2 + estimate_text_tokens(id);
    }
    total
}

/// Estimate total tokens across a message history.
pub fn estimate_messages_tokens<M: std::borrow::Borrow<Message>>(messages: &[M]) -> u64 {
    messages
        .iter()
        .map(|message| estimate_message_tokens(message.borrow()))
        .sum::<u64>()
        + 3
}

/// Estimate tokens consumed by provider tool schemas.
pub fn estimate_tool_schemas_tokens(tools: Option<&[Value]>) -> u64 {
    let Some(tools) = tools else {
        return 0;
    };
    tools
        .iter()
        .map(|t| estimate_text_tokens(&t.to_string()) + 6)
        .sum()
}

/// Offload oversized tool output through `offloader`, returning a compact
/// head+tail preview referencing the durable `artifact_id`.
pub fn maybe_offload_large_tool_result(
    offloader: Option<&dyn ArtifactOffloadPort>,
    tool_call_id: &str,
    tool_name: &str,
    content: &str,
    max_inline_chars: usize,
) -> Option<ToolOffloadNotice> {
    let limit = max_inline_chars.max(2_048);
    let char_count = content.chars().count();
    if char_count <= limit {
        return None;
    }
    let artifact_id = offloader?
        .offload_tool_result(tool_call_id, tool_name, content)
        .ok()?;
    let head: String = content.chars().take(OFFLOAD_HEAD_CHARS).collect();
    let tail: String = content
        .chars()
        .skip(char_count.saturating_sub(OFFLOAD_TAIL_CHARS))
        .collect();
    let omitted = char_count.saturating_sub(OFFLOAD_HEAD_CHARS + OFFLOAD_TAIL_CHARS);
    let preview = format!(
        "{head}\n\n[... {omitted} characters offloaded to durable artifact {artifact_id:?} \
         (total {char_count} chars). Call `read_artifact` with {{\"artifact_id\": \"{artifact_id}\"}} \
         to inspect the full output. ...]\n\n{tail}"
    );
    let compacted_chars = preview.chars().count();
    let compacted_tokens = estimate_text_tokens(&preview);
    Some(ToolOffloadNotice {
        artifact_id,
        original_chars: char_count,
        compacted_chars,
        compacted_tokens,
        preview,
    })
}

/// Split `messages` into `(prefix_end, summary_end)` aligned strictly to
/// protocol-valid turn boundaries (never splitting an assistant `tool_calls`
/// message from its following `Role::Tool` results), preserving system messages
/// at the head and recent messages within `preserve_budget_tokens` at the tail.
pub fn plan_compaction_candidate<M: std::borrow::Borrow<Message>>(
    messages: &[M],
    preserve_budget_tokens: u64,
    history_budget_tokens: u64,
) -> Option<CompactionCandidate> {
    let prefix_end = messages
        .iter()
        .take_while(|m| m.borrow().role == Role::System)
        .count();
    if messages.len() <= prefix_end + 2 {
        return None;
    }

    // Group non-system messages into atomic protocol units (Assistant+Tool results stay together).
    let mut units: Vec<(usize, usize, u64)> = Vec::new();
    let mut i = prefix_end;
    while i < messages.len() {
        let start = i;
        let mut tokens = estimate_message_tokens(messages[i].borrow());
        if messages[i].borrow().role == Role::Assistant
            && !messages[i].borrow().tool_calls.is_empty()
        {
            i += 1;
            while i < messages.len() && messages[i].borrow().role == Role::Tool {
                tokens += estimate_message_tokens(messages[i].borrow());
                i += 1;
            }
        } else {
            i += 1;
        }
        units.push((start, i, tokens));
    }
    if units.len() < 2 {
        return None;
    }

    // Walk backward from the end preserving at least 1 recent unit within `preserve_budget_tokens`.
    let mut kept_tokens: u64 = 0;
    let mut keep_from_unit = units.len();
    for idx in (0..units.len()).rev() {
        let unit_tokens = units[idx].2;
        if keep_from_unit < units.len() && kept_tokens + unit_tokens > preserve_budget_tokens {
            break;
        }
        kept_tokens += unit_tokens;
        keep_from_unit = idx;
        if kept_tokens >= preserve_budget_tokens {
            break;
        }
    }
    if keep_from_unit == 0 {
        // Always summarize at least the oldest unit when compaction is required.
        keep_from_unit = 1;
    }
    let summary_start = units[0].0;
    let summary_end = units[keep_from_unit - 1].1;
    if summary_end <= summary_start {
        return None;
    }

    // Build deterministic L1 projection (compact older large tool results outside the newest tail).
    let source: Vec<Message> = messages.iter().map(|m| m.borrow().clone()).collect();
    let mut l1 = source.clone();
    for msg in l1.iter_mut().take(summary_end) {
        if msg.role == Role::Tool && msg.content.chars().count() > L1_OLD_TOOL_PREVIEW_CHARS {
            let head: String = msg
                .content
                .chars()
                .take(L1_OLD_TOOL_PREVIEW_CHARS)
                .collect();
            msg.content = format!("{head}\n...[L1 preview truncated for context projection]");
        }
    }

    Some(retain_folded_human_history(
        CompactionCandidate {
            source,
            l1_projection: l1,
            summarized: (summary_start, summary_end),
            source_units: (summary_start, summary_end),
        },
        history_budget_tokens,
    ))
}

fn retain_folded_human_history(
    mut candidate: CompactionCandidate,
    history_budget_tokens: u64,
) -> CompactionCandidate {
    let folded = serialize_messages(&candidate.source[..candidate.source_units.1]);
    let Some(folded) = folded.as_array() else {
        return candidate;
    };
    let entries = collect_history_entries(
        folded,
        objective_anchor_index(folded),
        USER_VERBATIM_BUDGET_TOKENS.min(history_budget_tokens as usize) as i64,
        USER_VERBATIM_MAX_MESSAGES as i64,
    );
    if let Some(carrier) = make_history_carrier(&entries, true) {
        if let Some(content) = carrier["content"].as_str() {
            let mut message = Message::text(Role::User, content);
            message.retained_user_history = entries;
            // The opening request is retained even when it alone exceeds the
            // verbatim budget. A tight admission window cannot afford that
            // carrier; dropping it lets the summary and recent tail fit
            // instead of adopting a candidate that is still over the ceiling.
            if estimate_message_tokens(&message) > history_budget_tokens {
                return candidate;
            }
            candidate
                .l1_projection
                .insert(candidate.summarized.0, message);
            candidate.summarized.0 += 1;
            candidate.summarized.1 += 1;
        }
    }
    candidate
}

/// Build the summarization prompt reading original source evidence (never L1 previews).
pub fn build_summary_prompt(source_units: &[Message]) -> Vec<Message> {
    let mut transcript = String::new();
    for msg in source_units {
        transcript.push_str(&format!("[{}]: {}\n", msg.role.as_str(), msg.content));
        for call in &msg.tool_calls {
            transcript.push_str(&format!(
                "  -> tool_call {}({})\n",
                call.name, call.arguments
            ));
        }
    }
    vec![
        Message::text(
            Role::System,
            "You are a precise conversation context compactor. Summarize the prior conversation \
             history concisely while preserving every concrete decision, file path, symbol name, \
             error message, tool outcome, and pending goal. Do not call tools.",
        ),
        Message::text(
            Role::User,
            format!("Summarize the following conversation segment:\n\n{transcript}"),
        ),
    ]
}

/// A scheduled text view folds whole request/reply pairs. The latest
/// request and its role boundary survive even if the requested retention
/// budget only fits a smaller tail.
fn scheduled_text_candidate<M: std::borrow::Borrow<Message>>(
    messages: &[M],
    budget: &AdmissionBudget,
) -> Option<CompactionCandidate> {
    let opening = messages
        .iter()
        .take_while(|message| message.borrow().role == Role::System)
        .count();
    let history = messages.get(opening..)?;
    if history.is_empty() || history.last()?.borrow().role != Role::User {
        return None;
    }
    for (index, message) in history.iter().enumerate() {
        let message = message.borrow();
        let role = if index % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        if message.role != role
            || message.content.is_empty()
            || !message.images.is_empty()
            || !message.videos.is_empty()
            || !message.tool_calls.is_empty()
            || message.tool_call_id.is_some()
        {
            return None;
        }
    }
    let requests: Vec<_> = (opening..messages.len()).step_by(2).collect();
    let costs: Vec<_> = history
        .chunks(2)
        .map(|turn| estimate_messages_tokens(turn) as i64)
        .collect();
    let boundary = raw_turn_boundary_from_costs(
        &requests,
        &costs,
        messages.len(),
        manual_preserve_budget(budget.context_window.saturating_sub(budget.output_tokens)),
        MAX_PRESERVE_TURNS,
    );
    if boundary <= opening {
        return None;
    }
    let source: Vec<Message> = messages.iter().map(|m| m.borrow().clone()).collect();
    Some(retain_folded_human_history(
        CompactionCandidate {
            l1_projection: source.clone(),
            source,
            summarized: (opening, boundary),
            source_units: (opening, boundary),
        },
        USER_VERBATIM_BUDGET_TOKENS as u64,
    ))
}

/// Result of enforcing prompt admission and automatic L2 compaction before a round.
#[derive(Debug, Clone, PartialEq)]
pub enum ContextEnforcement {
    Admitted {
        compacted: bool,
        events: Vec<(&'static str, Value)>,
    },
    Refused(Refusal),
    Cancelled,
}

/// Enforce context admission budget on `messages` before dispatching round `round_num`.
/// Performs automatic L2 summary compaction when over ceiling and archives the
/// original history durably before adopting the compacted view. Reports the
/// provider's usage even when the summary cannot be adopted.
#[allow(clippy::too_many_arguments)]
pub fn enforce_context_before_round(
    cfg: &ContextBudgetConfig,
    model: &str,
    round_num: u32,
    messages: &mut Vec<std::sync::Arc<Message>>,
    provider: &dyn ProviderPort,
    store: &dyn DurableStore,
    cancel: &CancelToken,
    summary_usage: &mut Option<Value>,
    scheduled: Option<&ScheduledSummary<'_>>,
) -> ContextEnforcement {
    restore_checklist(messages, cfg.checklist.as_ref());
    let budget = cfg.admission_budget();
    let tokens_before = estimate_messages_tokens(messages) + cfg.tool_schema_tokens;
    let measured = PromptMeasurement {
        total_tokens: tokens_before,
        tool_schema_tokens: cfg.tool_schema_tokens,
    };

    let original_view = || ContextEnforcement::Admitted {
        compacted: false,
        events: Vec::new(),
    };
    let admission = admit(measured, &budget);
    if let Admission::Refuse(refusal) = admission {
        return if scheduled.is_some() {
            original_view()
        } else {
            ContextEnforcement::Refused(refusal)
        };
    }
    if cancel.is_cancelled()
        && (scheduled.is_some() || matches!(admission, Admission::CompactionRequired { .. }))
    {
        return ContextEnforcement::Cancelled;
    }
    let candidate = if scheduled.is_some() {
        scheduled_summary_prompt(messages, &budget)
    } else if let Admission::CompactionRequired {
        preserve_budget_tokens,
        ..
    } = admission
    {
        let preserve = preserve_budget_tokens.min(budget.hard_ceiling / 2).max(64);
        plan_compaction_candidate(messages, preserve, preserve).map(|candidate| {
            let prompt = build_summary_prompt(candidate.summary_input());
            (candidate, prompt)
        })
    } else {
        None
    };
    let Some((candidate, prompt)) = candidate else {
        return if scheduled.is_some() || matches!(admission, Admission::Admit) {
            original_view()
        } else {
            ContextEnforcement::Refused(Refusal::StillOverCeiling {
                total_tokens: tokens_before,
                hard_ceiling: budget.hard_ceiling,
            })
        };
    };
    let trigger = if scheduled.is_some() {
        "manual"
    } else {
        "window"
    };
    let summary_req = ProviderRequest::new(model.to_owned(), prompt, round_num, false);
    {
        if cancel.is_cancelled() {
            return ContextEnforcement::Cancelled;
        }
        let msgs_before = messages.len() as i64;
        let archive_scope = scheduled.map(|scope| {
            format!(
                "{}:{}:{}",
                cfg.conversation_id, scope.request_id, scope.attempt_id
            )
        });
        let archive_id = compaction_archive_id(
            archive_scope.as_deref().unwrap_or(&cfg.conversation_id),
            round_num,
            tokens_before,
        );
        let ts_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(1_700_000_000);
        let mut events: Vec<(&'static str, Value)> = Vec::new();
        events.push((
                "compaction",
                json!({
                    "archiveId": archive_id,
                    "convId": cfg.conversation_id,
                    "trigger": trigger,
                    "roundNum": i64::from(round_num.saturating_sub(1)),
                    "tokensBefore": tokens_before as i64,
                    "tokensAfter": 0,
                    "tokenCountKind": "estimated",
                    "msgsBefore": msgs_before,
                    "msgsAfter": 0,
                    "model": model,
                    "reason": if scheduled.is_some() {
                        "owner scheduled working-view compaction".to_owned()
                    } else {
                        format!("estimated prompt tokens ({tokens_before}) exceeded context budget ({})", budget.hard_ceiling)
                    },
                    "snapshotKind": "pre_compaction_transcript",
                    "ts": ts_secs,
                }),
            ));

        let provider = scheduled.map_or(provider, |scope| scope.provider);
        let outcome = provider.stream(&summary_req, &mut |_| {}, cancel);
        if let ProviderOutcome::Completed { usage, .. } = &outcome {
            if usage.as_object().is_some_and(|fields| !fields.is_empty()) {
                *summary_usage = Some(usage.clone());
            }
        }
        if cancel.is_cancelled() {
            return ContextEnforcement::Cancelled;
        }
        let verdict = summary_verdict(&outcome);
        let summary_text = match &verdict {
            Ok(text) => text.clone(),
            Err(_) => String::new(),
        };
        let mut receipt_obj = serde_json::Map::new();
        receipt_obj.insert("format".into(), json!("tofu.compaction-receipt/v1"));
        receipt_obj.insert("status".into(), json!("completed"));
        receipt_obj.insert("trigger".into(), json!(trigger));
        receipt_obj.insert("model".into(), json!(model));
        receipt_obj.insert("tokensBefore".into(), json!(tokens_before as i64));

        let adoption_res = match candidate.adoption(verdict, cfg.checklist.as_ref()) {
            Ok(pending) => {
                let candidate_tokens =
                    estimate_messages_tokens(&pending.view) + cfg.tool_schema_tokens;
                // A candidate still above the physical ceiling cannot be
                // admitted after adoption; keep the source view instead of
                // replacing it with a view the dispatcher must refuse.
                let fits = candidate_tokens <= budget.hard_ceiling;
                receipt_obj.insert("tokensAfter".into(), json!(candidate_tokens as i64));
                receipt_obj.insert("msgsBefore".into(), json!(msgs_before));
                receipt_obj.insert("msgsAfter".into(), json!(pending.view.len() as i64));
                let mut archive_doc = pending.archive.clone();
                if let Some(obj) = archive_doc.as_object_mut() {
                    obj.insert("archiveId".into(), json!(archive_id));
                    obj.insert("trigger".into(), json!(trigger));
                    // Durable Turns and the Unified Context Ledger already retain
                    // conversation history; omit duplicating the full pre-compaction
                    // transcript snapshot while preserving counts, summary, receipt,
                    // and the adopted post-compaction working view.
                    obj.insert("messages".into(), json!([]));
                    obj.insert("msgsBefore".into(), json!(msgs_before));
                    obj.insert("postMessages".into(), serialize_messages(&pending.view));
                    obj.insert("summary".into(), json!(summary_text));
                    obj.insert("tokensBefore".into(), json!(tokens_before as i64));
                    obj.insert("tokensAfter".into(), json!(candidate_tokens as i64));
                    obj.insert("receipt".into(), Value::Object(receipt_obj.clone()));
                }
                let archived = store.save_compaction_archive(&archive_doc);
                pending.commit(archived, fits, messages)
            }
            Err(failure) => CompactionResult::Kept {
                failure: Some(failure.code().to_owned()),
            },
        };

        restore_checklist(messages, cfg.checklist.as_ref());
        let tokens_after = estimate_messages_tokens(messages) + cfg.tool_schema_tokens;
        let after_measured = PromptMeasurement {
            total_tokens: tokens_after,
            tool_schema_tokens: cfg.tool_schema_tokens,
        };

        // A scheduled summary is optional. Its quote does not change
        // ordinary reply admission if no working view was adopted.
        if scheduled.is_some() && adoption_res != CompactionResult::Adopted {
            return ContextEnforcement::Admitted {
                compacted: false,
                events,
            };
        }
        match admit_after_compaction(after_measured, &budget, &adoption_res) {
            Admission::Admit => {
                if adoption_res == CompactionResult::Adopted {
                    let reduction_pct = if tokens_before > 0 {
                        ((tokens_before.saturating_sub(tokens_after) as f64)
                            / (tokens_before as f64))
                            * 100.0
                    } else {
                        0.0
                    };
                    events.push((
                        "compaction_done",
                        json!({
                            "archiveId": archive_id,
                            "convId": cfg.conversation_id,
                            "trigger": trigger,
                            "tokensBefore": tokens_before as i64,
                            "tokensAfter": tokens_after as i64,
                            "tokenCountKind": "estimated",
                            "msgsBefore": msgs_before,
                            "msgsAfter": messages.len() as i64,
                            "reductionPct": (reduction_pct * 10.0).round() / 10.0,
                            "roundNum": i64::from(round_num.saturating_sub(1)),
                            "receipt": Value::Object(receipt_obj),
                        }),
                    ));
                }
                ContextEnforcement::Admitted {
                    compacted: adoption_res == CompactionResult::Adopted,
                    events,
                }
            }
            Admission::Refuse(refusal) => ContextEnforcement::Refused(refusal),
            Admission::CompactionRequired { .. } => {
                ContextEnforcement::Refused(Refusal::CompactionFailed {
                    reason: SummaryFailure::Incomplete.code().to_owned(),
                    total_tokens: tokens_after,
                })
            }
        }
    }
}

fn scheduled_summary_prompt<M: std::borrow::Borrow<Message>>(
    messages: &[M],
    budget: &AdmissionBudget,
) -> Option<(CompactionCandidate, Vec<Message>)> {
    let candidate = scheduled_text_candidate(messages, budget)?;
    let prompt = build_summary_prompt(candidate.summary_input());
    let input_window = budget.context_window.saturating_sub(budget.output_tokens);
    (estimate_messages_tokens(&prompt) <= input_window).then_some((candidate, prompt))
}

pub(super) fn can_schedule_summary<M: std::borrow::Borrow<Message>>(
    cfg: &ContextBudgetConfig,
    messages: &[M],
) -> bool {
    let budget = cfg.admission_budget();
    let measured = PromptMeasurement {
        total_tokens: estimate_messages_tokens(messages) + cfg.tool_schema_tokens,
        tool_schema_tokens: cfg.tool_schema_tokens,
    };
    !matches!(admit(measured, &budget), Admission::Refuse(_))
        && scheduled_summary_prompt(messages, &budget).is_some()
}

fn serialize_messages(messages: &[Message]) -> Value {
    Value::Array(
        messages
            .iter()
            .map(super::checkpoint::message_json)
            .collect(),
    )
}

fn compaction_archive_id(conv_id: &str, round_num: u32, tokens_before: u64) -> String {
    let digest = Sha256::digest(format!("{conv_id}:{round_num}:{tokens_before}").as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("cmp-{hex}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::ToolCall;

    #[test]
    fn planner_preserves_system_prompt_and_tool_call_pair_boundaries() {
        let messages = vec![
            Message::text(Role::System, "system instructions"),
            Message::text(Role::User, "first question"),
            Message {
                retained_user_history: Vec::new(),
                images: Vec::new(),
                videos: Vec::new(),
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.rs"}"#.into(),
                }],
                tool_call_id: None,
                ..Message::default()
            },
            Message::tool_result("c1", "x".repeat(2000)),
            Message::text(Role::User, "latest question"),
            Message::text(Role::Assistant, "latest answer"),
        ];
        let cand =
            plan_compaction_candidate(&messages, 50, USER_VERBATIM_BUDGET_TOKENS as u64).unwrap();
        // System message at index 0 is never summarized.
        assert_eq!(cand.source_units.0, 1);
        assert!(cand.l1_projection[1].content.contains("first question"));
        // Assistant and Tool result stay together as an atomic unit.
        assert!(cand.source_units.1 >= 4);
        assert!(cand.l1_projection[4].content.contains("L1 preview"));
        let row = super::super::checkpoint::message_json(&cand.l1_projection[1]);
        let retained = super::super::recovery::parse_checkpoint_messages(&json!([row])).unwrap();
        assert_eq!(&retained[0], &cand.l1_projection[1]);
        // Source preserves original un-truncated tool result for summary!
        assert_eq!(cand.source[3].content.len(), 2000);
    }

    #[test]
    fn a_tight_window_drops_a_history_carrier_it_cannot_afford() {
        let messages = vec![
            Message::text(Role::System, "system instructions"),
            Message::text(
                Role::User,
                format!("opening request {}", "word ".repeat(2_000)),
            ),
            Message::text(Role::Assistant, "acknowledged"),
            Message::text(Role::User, "latest question"),
        ];
        let candidate = plan_compaction_candidate(&messages, 64, 64).unwrap();
        assert!(
            candidate
                .l1_projection
                .iter()
                .all(|message| message.retained_user_history.is_empty()),
            "an opening request larger than the history budget must not be installed"
        );
    }

    #[test]
    fn large_tool_result_offloads_to_artifact_and_preserves_head_and_tail() {
        struct MockOffload;
        impl ArtifactOffloadPort for MockOffload {
            fn offload_tool_result(
                &self,
                id: &str,
                _tool: &str,
                _content: &str,
            ) -> Result<String, String> {
                Ok(format!("art-{id}"))
            }
        }
        let big = format!("START-{}END", "A".repeat(30_000));
        let notice =
            maybe_offload_large_tool_result(Some(&MockOffload), "tc1", "run_command", &big, 10_000)
                .unwrap();
        assert_eq!(notice.artifact_id, "art-tc1");
        assert!(notice.preview.starts_with("START-"));
        assert!(notice.preview.ends_with("END"));
        assert!(notice.preview.contains("read_artifact"));
        assert!(notice.compacted_chars < notice.original_chars);
    }
}
