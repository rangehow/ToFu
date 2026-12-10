//! Production context composition, token budget estimation, L1 tool-result
//! artifact offloading, and automatic L2 summary compaction driver for
//! `tofu-engine serve`.
//!
//! Composes the pure policy in [`super::compaction`] with:
//! - Deterministic calibrated token estimation (ASCII chars/4, CJK
//!   1.5/char, dense base64-like runs at full length; see
//!   [`estimate_text_tokens`]),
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

/// Calibrated fast token estimator for engine admission: ASCII prose at
/// roughly chars/4, non-ASCII (CJK) at 1.5 tokens/char, and dense
/// base64-like runs (long high-entropy alphanumeric runs) at full length
/// — a plain chars/4 estimator undercounts those several-fold for
/// serving tokenizers, which caused the historical fatal-loop overflow.
/// This intentionally differs from `tofu_compaction`'s
/// `cheap_estimate_text` (chars/3): admission ceilings, tool-schema
/// floors, and preserve budgets in this module are calibrated in these
/// units, and delegating to the /3 heuristic inflated tool schemas past
/// small windows (`ToolSchemaFloor` refusals on otherwise valid routes).
/// Message framing overhead is added by [`estimate_message_tokens`].
pub fn estimate_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    let mut dense_chars: u64 = 0;
    let mut run_len: u64 = 0;
    let mut seen = [false; 128];
    let mut touched: Vec<u8> = Vec::new();
    let mut flush_run = |run_len: u64, touched: &mut Vec<u8>, seen: &mut [bool; 128]| {
        if run_len >= 40 && touched.len() >= 16 {
            dense_chars += run_len;
        }
        for byte in touched.drain(..) {
            seen[byte as usize] = false;
        }
    };
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
        if ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=' {
            let byte = ch as u8;
            if !seen[byte as usize] {
                seen[byte as usize] = true;
                touched.push(byte);
            }
            run_len += 1;
        } else if run_len > 0 {
            flush_run(run_len, &mut touched, &mut seen);
            run_len = 0;
        }
    }
    if run_len > 0 {
        flush_run(run_len, &mut touched, &mut seen);
    }
    let plain_ascii = ascii_chars.saturating_sub(dense_chars);
    let ascii_tok = plain_ascii.div_ceil(4);
    let non_ascii_tok = (non_ascii_chars * 3).div_ceil(2);
    (ascii_tok + non_ascii_tok + dense_chars).max(1)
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
pub fn build_summary_prompt(source_units: &[Message], input_token_budget: u64) -> Vec<Message> {
    // Bounded by construction: the shared compaction prompt formatter
    // (`tofu_compaction::prompt`) renders the segment with elision —
    // user requests verbatim, tool results as bounded evidence receipts,
    // middle assistant turns dropped first. The previous implementation
    // concatenated the whole segment unbounded, so an over-window summary
    // input could only fail at the provider. The estimator itself is the
    // post-check: while the rendered prompt still exceeds the input
    // window, halve the character budget and re-render. User content is
    // never elided, so the loop terminates at the user-only rendering;
    // callers refuse typed when even that exceeds the window.
    let serialized = serialize_messages(source_units);
    let serialized = serialized.as_array().cloned().unwrap_or_default();
    let system = Message::text(
        Role::System,
        "You are a precise conversation context compactor. Summarize the prior conversation \
         history concisely while preserving every concrete decision, file path, symbol name, \
         error message, tool outcome, and pending goal. Do not call tools.",
    );
    let mut char_budget = (input_token_budget as usize).saturating_mul(3);
    loop {
        let (formatted, _, _) =
            tofu_compaction::prompt::format_messages_for_summary(&serialized, Some(char_budget));
        let prompt = vec![
            system.clone(),
            Message::text(
                Role::User,
                format!("Summarize the following conversation segment:\n\n{formatted}"),
            ),
        ];
        if estimate_messages_tokens(&prompt) <= input_token_budget || char_budget == 0 {
            return prompt;
        }
        char_budget /= 2;
    }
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
    /// Refusals carry their events too, so a failed compaction settles
    /// its opening event with an honest failed receipt instead of the
    /// event vanishing with the refusal.
    Refused {
        refusal: Refusal,
        events: Vec<(&'static str, Value)>,
    },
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
            ContextEnforcement::Refused {
                refusal,
                events: Vec::new(),
            }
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
            let input_window = budget.context_window.saturating_sub(budget.output_tokens);
            let prompt = build_summary_prompt(candidate.summary_input(), input_window);
            (candidate, prompt)
        })
    } else {
        None
    };
    let Some((candidate, prompt)) = candidate else {
        return if scheduled.is_some() || matches!(admission, Admission::Admit) {
            original_view()
        } else {
            ContextEnforcement::Refused {
                refusal: Refusal::StillOverCeiling {
                    total_tokens: tokens_before,
                    hard_ceiling: budget.hard_ceiling,
                },
                events: Vec::new(),
            }
        };
    };
    // The bounded prompt builder already elides to the input window when
    // it can; if verbatim user content alone still does not fit, refuse
    // typed here instead of sending an over-window summary request to
    // the provider (scheduled summaries already fit-checked upstream).
    if scheduled.is_none() {
        let input_window = budget.context_window.saturating_sub(budget.output_tokens);
        let prompt_tokens = estimate_messages_tokens(&prompt);
        if prompt_tokens > input_window {
            return ContextEnforcement::Refused {
                refusal: Refusal::StillOverCeiling {
                    total_tokens: prompt_tokens,
                    hard_ceiling: input_window,
                },
                events: Vec::new(),
            };
        }
    }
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
        // The receipt is built from the verdict that actually happened:
        // "completed" only on the adoption path. A failed summary settles
        // with an honest failed receipt (below) instead of claiming
        // completion before the outcome is known.
        let mut receipt_obj = serde_json::Map::new();
        let mut failure_code: Option<String> = None;

        let adoption_res = match candidate.adoption(verdict, cfg.checklist.as_ref()) {
            Ok(pending) => {
                receipt_obj.insert("format".into(), json!("tofu.compaction-receipt/v1"));
                receipt_obj.insert("status".into(), json!("completed"));
                receipt_obj.insert("trigger".into(), json!(trigger));
                receipt_obj.insert("model".into(), json!(model));
                receipt_obj.insert("tokensBefore".into(), json!(tokens_before as i64));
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
            Err(failure) => {
                failure_code = Some(failure.code().to_owned());
                let mut failed = super::compaction::failed_attempt_receipt(trigger, failure)
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                failed.insert(
                    "schemaVersion".into(),
                    json!(tofu_compaction::receipt::COMPACTION_RECEIPT_SCHEMA_VERSION),
                );
                failed.insert("format".into(), json!("tofu.compaction-receipt/v1"));
                failed.insert("model".into(), json!(model));
                failed.insert("tokensBefore".into(), json!(tokens_before as i64));
                failed.insert("tokensAfter".into(), json!(tokens_before as i64));
                failed.insert("msgsBefore".into(), json!(msgs_before));
                failed.insert("msgsAfter".into(), json!(msgs_before));
                receipt_obj = failed;
                CompactionResult::Kept {
                    failure: Some(failure.code().to_owned()),
                }
            }
        };

        restore_checklist(messages, cfg.checklist.as_ref());
        let tokens_after = estimate_messages_tokens(messages) + cfg.tool_schema_tokens;
        let after_measured = PromptMeasurement {
            total_tokens: tokens_after,
            tool_schema_tokens: cfg.tool_schema_tokens,
        };

        // Settle the initial compaction event honestly on failure too:
        // the done event carries the failed receipt (never a completion
        // claim) on every return path below, scheduled or refused.
        if failure_code.is_some() {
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
                    "reductionPct": tofu_compaction::common::reduction_pct(
                        tokens_before as i64,
                        tokens_after as i64,
                    ),
                    "roundNum": i64::from(round_num.saturating_sub(1)),
                    "receipt": Value::Object(receipt_obj.clone()),
                }),
            ));
        }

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
            Admission::Refuse(refusal) => ContextEnforcement::Refused { refusal, events },
            Admission::CompactionRequired { .. } => ContextEnforcement::Refused {
                refusal: Refusal::CompactionFailed {
                    reason: SummaryFailure::Incomplete.code().to_owned(),
                    total_tokens: tokens_after,
                },
                events,
            },
        }
    }
}

fn scheduled_summary_prompt<M: std::borrow::Borrow<Message>>(
    messages: &[M],
    budget: &AdmissionBudget,
) -> Option<(CompactionCandidate, Vec<Message>)> {
    let candidate = scheduled_text_candidate(messages, budget)?;
    let input_window = budget.context_window.saturating_sub(budget.output_tokens);
    let prompt = build_summary_prompt(candidate.summary_input(), input_window);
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
    fn text_estimator_is_calibrated_and_dense_aware() {
        // Admission-calibrated contract: ASCII prose at chars/4 and CJK
        // at 1.5/char (the units admission ceilings and tool-schema
        // floors are calibrated in), while dense/high-entropy runs are
        // counted at full length — a plain chars/4 estimator undercounts
        // base64 several-fold for serving tokenizers (the historical
        // fatal-loop failure mode), so this pins the property.
        let dense = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".repeat(4);
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("abcd"), 1);
        assert_eq!(estimate_text_tokens("abcdefgh"), 2);
        // 16 CJK chars at 1.5 tokens/char.
        assert_eq!(
            estimate_text_tokens(&"你好世界这是一段中文文本用于估算"),
            24
        );
        let dense_cost = estimate_text_tokens(&dense);
        assert!(
            dense_cost >= dense.len() as u64 / 2,
            "dense run undercounted: {dense_cost} for {} chars",
            dense.len()
        );
        // Message framing is additive on top of the calibrated text estimate.
        let bare = Message::text(Role::User, "hello");
        let with_call = Message {
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "run_command".into(),
                arguments: "{}".into(),
            }],
            ..bare.clone()
        };
        assert!(estimate_message_tokens(&with_call) > estimate_message_tokens(&bare));
        assert_eq!(estimate_text_tokens(""), 0);
    }

    #[test]
    fn summary_prompt_is_bounded_preserves_users_and_bounds_tool_evidence() {
        // The summary dispatch must never receive an over-window prompt:
        // middle assistant/tool bulk elides, user requests survive
        // verbatim, and tool results arrive as bounded evidence previews.
        let tool_bulk = format!("HEAD-MARKER {} TAIL-MARKER", "t".repeat(60_000));
        let source = vec![
            Message::text(Role::System, "internal policy"),
            Message::text(Role::User, "OPENING-REQUEST verbatim"),
            Message {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "run_command".into(),
                    arguments: "{\"command\":\"tests\"}".into(),
                }],
                ..Message::default()
            },
            Message::tool_result("c1", &tool_bulk),
            Message::text(
                Role::Assistant,
                format!("middle bulk {}", "a".repeat(60_000)),
            ),
            Message::text(Role::User, "LATEST-REQUEST verbatim"),
        ];
        for budget in [8_000u64, 2_000, 500] {
            let prompt = build_summary_prompt(&source, budget);
            let rendered: String = prompt.iter().map(|m| m.content.as_str()).collect();
            assert!(
                rendered.contains("OPENING-REQUEST verbatim"),
                "budget {budget}"
            );
            assert!(
                rendered.contains("LATEST-REQUEST verbatim"),
                "budget {budget}"
            );
            assert!(
                estimate_messages_tokens(&prompt) <= budget,
                "prompt over budget {budget}: {} tokens",
                estimate_messages_tokens(&prompt)
            );
            // Tool evidence is present but bounded: its head survives
            // while the 60k bulk does not.
            assert!(rendered.contains("HEAD-MARKER"), "budget {budget}");
            assert!(
                !rendered.contains(&"t".repeat(10_000)),
                "tool bulk must be elided/bounded at budget {budget}"
            );
            assert!(
                rendered.len() < tool_bulk.len(),
                "rendered prompt must shrink the evidence at budget {budget}"
            );
        }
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

    #[test]
    fn failed_summary_settles_with_typed_failed_receipt_not_completed() {
        use crate::engine::cancel::CancelToken;
        use crate::engine::ports::ProviderPort;
        use crate::engine::ports::StreamItem;
        use crate::engine::types::ProviderOutcome;
        use std::sync::Arc;

        struct FixedOutcome(ProviderOutcome);
        impl ProviderPort for FixedOutcome {
            fn stream(
                &self,
                _request: &ProviderRequest,
                _on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                self.0.clone()
            }
        }

        fn over_window_view() -> Vec<Arc<Message>> {
            vec![
                Arc::new(Message::text(Role::System, "system policy")),
                Arc::new(Message::text(Role::User, "opening request")),
                Arc::new(Message::text(
                    Role::Assistant,
                    format!("settled evidence {}", "detail ".repeat(6_000)),
                )),
                Arc::new(Message::text(Role::User, "latest request")),
            ]
        }

        let cfg = ContextBudgetConfig::new("conv-1", 16_000, 2_000);
        let store = crate::engine::memory_store::MemoryStore::new();

        // Auth refusal: typed permission cause, refusal carries it, and the
        // compaction_done event settles with a FAILED receipt (the initial
        // compaction event must never be left claiming completion).
        let auth_provider = FixedOutcome(ProviderOutcome::HttpError {
            status: 401,
            detail: "unauthorized".into(),
            partial_text: String::new(),
        });
        let mut messages = over_window_view();
        let original_len = messages.len();
        let mut usage = None;
        let result = enforce_context_before_round(
            &cfg,
            "model",
            1,
            &mut messages,
            &auth_provider,
            &store,
            &CancelToken::new(),
            &mut usage,
            None,
        );
        match &result {
            ContextEnforcement::Refused { refusal, events } => {
                match refusal {
                    Refusal::CompactionFailed { reason, .. } => {
                        assert_eq!(reason, "summary_permission_denied");
                    }
                    other => panic!("expected CompactionFailed, got {other:?}"),
                }
                // The opening compaction event settles with a FAILED
                // receipt carried on the refusal — never a completion claim.
                let done = events
                    .iter()
                    .find(|(name, _)| *name == "compaction_done")
                    .expect("failed done event");
                assert_eq!(done.1["receipt"]["status"], "failed");
                assert_eq!(
                    done.1["receipt"]["outcomeReason"],
                    "summary_permission_denied"
                );
                assert_eq!(done.1["receipt"]["summary"]["accepted"], json!(false));
                assert_eq!(
                    done.1["receipt"]["summary"]["failure"]["code"],
                    "summary_permission_denied"
                );
            }
            other => panic!("expected typed refusal, got {other:?}"),
        }
        assert_eq!(
            messages.len(),
            original_len,
            "failed compaction adopts nothing"
        );

        // Success path still completes with the completed receipt shape.
        let ok_provider = FixedOutcome(ProviderOutcome::Completed {
            text: "## Objective\nDone".into(),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        });
        let mut messages = over_window_view();
        let mut usage = None;
        let result = enforce_context_before_round(
            &cfg,
            "model",
            1,
            &mut messages,
            &ok_provider,
            &store,
            &CancelToken::new(),
            &mut usage,
            None,
        );
        match result {
            ContextEnforcement::Admitted { compacted, events } => {
                assert!(compacted, "verified summary adopted");
                let done = events
                    .iter()
                    .find(|(name, _)| *name == "compaction_done")
                    .expect("done event");
                assert_eq!(done.1["receipt"]["status"], "completed");
                assert!(
                    done.1["tokensAfter"].as_u64().unwrap()
                        < done.1["tokensBefore"].as_u64().unwrap()
                );
            }
            other => panic!("expected admitted compaction, got {other:?}"),
        }
    }
}
