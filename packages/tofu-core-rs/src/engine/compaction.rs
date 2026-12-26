//! Compaction admission and adoption policy: an overfull prompt is refused,
//! never head-truncated; a summary replaces sources only when verified
//! complete and durably archived; the active checklist always survives.
//!
//! Replaces, for the engine loop:
//! - `packages/tofu-compaction/src`
//!   with `_tokens::_usable_context` (:631) and
//!   `_compaction_trigger_threshold` (:805), constants from `_constants`
//!   (`_OUTPUT_RESERVE`, `_COMPACTION_RESERVE`, `_SUMMARY_TRIGGER_RATIO`) and
//!   `_tokens::_MIN_USABLE_RATIO`;
//! - the decisions of `_prompt_admission::enforce_dispatch_prompt_limit`
//!   (:201), including `_MIN/_MAX_SUMMARY_PRESERVE_TOKENS`;
//! - the completion gate of `_layer2/_summary_transport` (:139, :218) and
//!   `_layer2/_summary` (`summary_empty`);
//! - the joint L1/L2 detached candidate and its durable adoption
//!   (`_layer2/_preparation`, `_projection`, `_compact`);
//! - `llm_fallback/_credential_recovery::call_with_credential_recovery`
//!   (`_CREDENTIAL_PREPARE_MAX_ATTEMPTS`, `_CREDENTIAL_PREPARE_RECOVERY_SECONDS`);
//! - `context_composer/checklist` restoration with `packages/tofu-core-rs/src/tools_catalog`
//!   rendering and bounds.
//!
//! Contract: `docs/CONTEXT_COMPACTION.md` "Complete summaries without a
//! wall-clock deadline", "One provider-independent compaction owner"
//! (every L2 rewrite is this local compactor; no provider compaction control
//! exists in this API), "Durable adoption and Continue", "Credential-outage
//! robustness", "Authoritative checklist restoration".
//!
//! Entry points, in loop order before each provider request:
//! `restore_checklist` → (caller measures tokens) → `AdmissionBudget::resolve`
//! → `admit` → on `CompactionRequired`: build a `CompactionCandidate` (the L1
//! projection is the caller's), `summary_verdict` on the summary outcome,
//! `carry_checklist`, re-measure, `CompactionCandidate::adoption` → archive
//! through the store → `PendingAdoption::commit` → `admit_after_compaction`.
//! `credential_retry` is the pre-ingress prepare-recovery policy: in this
//! composition route/credential resolution already happened before dispatch,
//! so verdict failures are typed (`summary_verdict`) and settled honestly
//! by the caller instead of retried here.
//! Token counts are inputs; the token counter is not part of this module.
//! Pure: no I/O, no clock (elapsed time is an input).

use std::time::Duration;

use serde_json::{json, Value};

use super::types::{Message, ProviderOutcome, Role};

/// `_constants._OUTPUT_RESERVE` (single source of truth in `tofu-compaction`).
pub const OUTPUT_RESERVE_TOKENS: u64 = tofu_compaction::tokens::OUTPUT_RESERVE as u64;
/// `_constants._COMPACTION_RESERVE` (single source of truth in `tofu-compaction`).
pub const COMPACTION_RESERVE_TOKENS: u64 = tofu_compaction::tokens::COMPACTION_RESERVE as u64;
/// `_tokens._MIN_USABLE_RATIO` (single source of truth in `tofu-compaction`).
pub const MIN_USABLE_RATIO: f64 = tofu_compaction::tokens::MIN_USABLE_RATIO;
/// `_constants._SUMMARY_TRIGGER_RATIO` (single source of truth in `tofu-compaction`).
pub use tofu_compaction::tokens::SUMMARY_TRIGGER_RATIO;
/// `_prompt_admission._MIN_SUMMARY_PRESERVE_TOKENS` / `_MAX_…`.
pub const MIN_SUMMARY_PRESERVE_TOKENS: u64 = 8_000;
pub const MAX_SUMMARY_PRESERVE_TOKENS: u64 = 32_000;
/// Finish reasons of a complete summary (`_summary_transport`).
pub const COMPLETE_SUMMARY_FINISH_REASONS: [&str; 4] =
    ["stop", "end_turn", "stop_sequence", "completed"];
/// `_credential_recovery._CREDENTIAL_PREPARE_MAX_ATTEMPTS`.
pub const CREDENTIAL_PREPARE_MAX_ATTEMPTS: u32 = 3;
/// `_credential_recovery._CREDENTIAL_PREPARE_RECOVERY_SECONDS`.
pub const CREDENTIAL_PREPARE_RECOVERY: Duration = Duration::from_secs(30);
/// `packages/tofu-core-rs/src/tools_catalog` bounds.
pub const TODO_MAX_ITEMS: usize = 24;
pub const TODO_MAX_CONTENT_CHARS: usize = 512;
pub const TODO_MAX_EXPLANATION_CHARS: usize = 2048;
pub const TODO_MAX_RESTORED_ITEMS: usize = 144;
/// `checklist.CHECKLIST_HEADING`.
pub const CHECKLIST_HEADING: &str = "## Active Task Checklist";

/// `_usable_context`: tokens left after output and compaction reserves,
/// floored at 70 % of the window.
pub fn usable_context(window: u64) -> u64 {
    let raw = window as i64 - (OUTPUT_RESERVE_TOKENS + COMPACTION_RESERVE_TOKENS) as i64;
    raw.max((window as f64 * MIN_USABLE_RATIO) as i64).max(0) as u64
}

/// `_compaction_trigger_threshold`'s window safety.
pub fn window_safety(window: u64) -> u64 {
    (usable_context(window) as f64 * SUMMARY_TRIGGER_RATIO) as u64
}

/// Unified input-token ceiling shared by [`AdmissionBudget`] and
/// `LedgerStorageConfig`: reserve output tokens against the physical
/// `context_window` first, then clamp the input budget to any explicit
/// provider tiered `pricing_cliff_tokens`.
pub fn pricing_cliff_input_ceiling(
    context_window: u64,
    output_tokens: u64,
    pricing_cliff_tokens: Option<u64>,
) -> u64 {
    let physical_input = context_window.saturating_sub(output_tokens);
    match pricing_cliff_tokens.filter(|&c| c > 0 && context_window > c) {
        Some(cliff) => physical_input.min(cliff),
        None => physical_input,
    }
}

/// Pre-cliff safety margin reserved below an input-only pricing cliff so
/// prompt admission and ledger compilation share one exact ceiling.
pub fn pricing_cliff_safety_margin(input_ceiling: u64) -> u64 {
    (input_ceiling / 50).max(1024)
}

/// The physical limits of one dispatch (`resolve_admission_budget`). There is
/// no round or economic input: a first round or a working-set target never
/// reduces route capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionBudget {
    pub context_window: u64,
    pub window_safety: u64,
    /// The resolved output reservation of this request.
    pub output_tokens: u64,
    /// The prompt ceiling; also the admission target.
    pub hard_ceiling: u64,
}

impl AdmissionBudget {
    pub fn resolve(context_window: u64, output_tokens: u64) -> Self {
        let safety = window_safety(context_window);
        let hard_ceiling = safety.min(context_window.saturating_sub(output_tokens));
        Self {
            context_window,
            window_safety: safety,
            output_tokens,
            hard_ceiling,
        }
    }

    /// Maximum prompt tokens that simultaneously satisfy `hard_ceiling`,
    /// `window_safety`, and `context_window - output_tokens` (0 when no room).
    fn effective_ceiling(&self) -> u64 {
        self.hard_ceiling
            .min(self.window_safety)
            .min(self.context_window.saturating_sub(self.output_tokens))
    }

    /// Returns `true` when the budget has strictly positive prompt headroom and
    /// `total_tokens` fits within both `effective_ceiling()` and
    /// `context_window` after reserving `output_tokens` (without overflowing).
    fn fits_prompt(&self, total_tokens: u64) -> bool {
        let ceiling = self.effective_ceiling();
        ceiling > 0
            && total_tokens <= ceiling
            && total_tokens.saturating_add(self.output_tokens) <= self.context_window
    }

    /// Resolve dispatch budget guarded ONLY by an explicit external provider
    /// pricing-tier cliff (`first_pricing_increase_boundary`) and optional 180K
    /// dispatch-only coordinator ceiling.
    ///
    /// Flat-priced 1M models (`pricing_cliff_tokens == None`, e.g.
    /// `deepseek-v4.1-flash`, `claude-opus-5.5`) retain their full physical
    /// context window without being mis-locked to 272K.
    pub fn resolve_with_pricing_cliff(
        context_window: u64,
        output_tokens: u64,
        is_dispatch_coordinator: bool,
        pricing_cliff_tokens: Option<u64>,
    ) -> Self {
        let mut budget = Self::resolve(context_window, output_tokens);
        if let Some(cliff) = pricing_cliff_tokens.filter(|&c| c > 0 && context_window > c) {
            // A tiered pricing cliff bounds prompt *input* tokens only: output
            // tokens are already reserved against the physical `context_window`
            // via `pricing_cliff_input_ceiling`. Never subtract OUTPUT_RESERVE
            // from an input-only pricing cliff.
            let input_ceiling =
                pricing_cliff_input_ceiling(context_window, output_tokens, Some(cliff));
            let cliff_safety = cliff.saturating_sub(pricing_cliff_safety_margin(cliff));
            budget.window_safety = budget.window_safety.min(cliff_safety);
            budget.hard_ceiling = budget.hard_ceiling.min(input_ceiling).min(cliff_safety);
        }
        if is_dispatch_coordinator {
            let cap = super::ledger_runtime::DISPATCH_COORDINATOR_HISTORY_CAP_TOKENS;
            budget.hard_ceiling = budget.hard_ceiling.min(cap);
            budget.window_safety = budget.window_safety.min(cap);
        }
        budget
    }

    /// Resolve dispatch budget for a concrete `(model_id, provider_id)` pair by
    /// consulting `tofu_core_utils::pricing::first_pricing_increase_boundary`.
    pub fn resolve_for_model(
        context_window: u64,
        output_tokens: u64,
        is_dispatch_coordinator: bool,
        model_id: Option<&str>,
        provider_id: Option<&str>,
    ) -> Self {
        let cliff = model_id
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .and_then(|m| {
                tofu_core_utils::pricing::first_pricing_increase_boundary(m, provider_id)
            });
        Self::resolve_with_pricing_cliff(
            context_window,
            output_tokens,
            is_dispatch_coordinator,
            cliff,
        )
    }

    /// Resolve dispatch budget with coordinator cap (without falsely locking
    /// flat-rate >272K models when no model pricing cliff was supplied).
    pub fn resolve_with_cost_guards(
        context_window: u64,
        output_tokens: u64,
        is_dispatch_coordinator: bool,
    ) -> Self {
        Self::resolve_with_pricing_cliff(
            context_window,
            output_tokens,
            is_dispatch_coordinator,
            None,
        )
    }
}

/// One full-prompt measurement (messages plus tool schemas), from the token
/// counter outside this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptMeasurement {
    pub total_tokens: u64,
    pub tool_schema_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Admit,
    /// The prompt is over the ceiling: compact on a detached candidate, the
    /// recent tail preserved within `preserve_budget_tokens`.
    CompactionRequired {
        message_target: u64,
        preserve_budget_tokens: u64,
    },
    /// Refused; no main-provider request is sent and no history is removed.
    Refuse(Refusal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `PromptTooLongError(reason='tool_schema_floor')`.
    ToolSchemaFloor {
        tool_schema_tokens: u64,
        hard_ceiling: u64,
    },
    /// `LocalRequestPreparationError(stage='prompt_admission_summary')`:
    /// summary credentials unavailable and the prompt still over.
    SummaryCredentialsUnavailable { total_tokens: u64 },
    /// `ContextCompactionError`: a known local summary failure.
    CompactionFailed { reason: String, total_tokens: u64 },
    /// `ContextCompactionError`: compaction did not get under the ceiling.
    StillOverCeiling {
        total_tokens: u64,
        hard_ceiling: u64,
    },
}

/// The first decision of `enforce_dispatch_prompt_limit`.
pub fn admit(measured: PromptMeasurement, budget: &AdmissionBudget) -> Admission {
    let target = budget.effective_ceiling();
    if budget.fits_prompt(measured.total_tokens) {
        return Admission::Admit;
    }
    if target <= measured.tool_schema_tokens {
        return Admission::Refuse(Refusal::ToolSchemaFloor {
            tool_schema_tokens: measured.tool_schema_tokens,
            hard_ceiling: budget.hard_ceiling,
        });
    }
    let message_target = target - measured.tool_schema_tokens;
    Admission::CompactionRequired {
        message_target,
        preserve_budget_tokens: (message_target / 4)
            .clamp(MIN_SUMMARY_PRESERVE_TOKENS, MAX_SUMMARY_PRESERVE_TOKENS),
    }
}

/// How the compaction attempt ended, as `admit_after_compaction` needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionResult {
    /// A candidate was adopted durably.
    Adopted,
    /// Nothing was adopted; `failure` names a known local summary failure
    /// (`SummaryFailure::code`), `None` when the attempt simply did not help.
    Kept { failure: Option<String> },
}

/// The decision after compaction (`enforce_dispatch_prompt_limit` tail).
/// There is no truncation outcome: a prompt that still does not fit (or faces
/// a degenerate zero-room budget) is refused with its typed reason. A failed
/// compaction defers to uncompacted dispatch only when the prompt still fits
/// and `output_tokens > 0` (matching
/// `tofu_compaction::pipeline_resume::admission_post_summary_decision`).
pub fn admit_after_compaction(
    after: PromptMeasurement,
    budget: &AdmissionBudget,
    result: &CompactionResult,
) -> Admission {
    let fits = budget.fits_prompt(after.total_tokens);
    match result {
        CompactionResult::Kept {
            failure: Some(code),
        } => {
            if fits && budget.output_tokens > 0 {
                return Admission::Admit;
            }
            if code == SummaryFailure::CredentialsUnavailable.code() {
                return Admission::Refuse(Refusal::SummaryCredentialsUnavailable {
                    total_tokens: after.total_tokens,
                });
            }
            Admission::Refuse(Refusal::CompactionFailed {
                reason: code.clone(),
                total_tokens: after.total_tokens,
            })
        }
        _ if fits => Admission::Admit,
        _ => Admission::Refuse(Refusal::StillOverCeiling {
            total_tokens: after.total_tokens,
            hard_ceiling: budget.hard_ceiling,
        }),
    }
}

/// Summary failure codes (`_summary_failure.SUMMARY_FAILURE_CODES` subset the
/// engine produces).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryFailure {
    Empty,
    Incomplete,
    Cancelled,
    DispatchFailed,
    CredentialsUnavailable,
    PermissionDenied,
}

impl SummaryFailure {
    pub fn code(self) -> &'static str {
        match self {
            SummaryFailure::Empty => "summary_empty",
            SummaryFailure::Incomplete => "summary_incomplete",
            SummaryFailure::Cancelled => "summary_cancelled",
            SummaryFailure::DispatchFailed => "summary_dispatch_failed",
            SummaryFailure::CredentialsUnavailable => "summary_credentials_unavailable",
            SummaryFailure::PermissionDenied => "summary_permission_denied",
        }
    }
}

/// Only a nonempty, provider-finished normal completion can become a
/// candidate. Length-limited, filtered, tool-call and unverified endings are
/// rejected and never clipped; elapsed time plays no part.
pub fn summary_verdict(outcome: &ProviderOutcome) -> Result<String, SummaryFailure> {
    match outcome {
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            ..
        } => {
            let finish = finish_reason.to_lowercase();
            if !tool_calls.is_empty() || !COMPLETE_SUMMARY_FINISH_REASONS.contains(&finish.as_str())
            {
                return Err(SummaryFailure::Incomplete);
            }
            if text.trim().is_empty() {
                return Err(SummaryFailure::Empty);
            }
            Ok(text.clone())
        }
        ProviderOutcome::Cancelled { .. } => Err(SummaryFailure::Cancelled),
        ProviderOutcome::ContentFilter { .. } | ProviderOutcome::Dropped { .. } => {
            Err(SummaryFailure::Incomplete)
        }
        // Auth refusals (401/403) reached the provider with rejected
        // credentials: type the cause instead of a generic dispatch
        // failure. No credential-prepare retry applies here — route and
        // credential resolution already happened at composition time,
        // before this dispatch existed to retry.
        ProviderOutcome::HttpError {
            status: 401 | 403, ..
        } => Err(SummaryFailure::PermissionDenied),
        ProviderOutcome::ContextOverflow { .. }
        | ProviderOutcome::HttpError { .. }
        | ProviderOutcome::Internal { .. }
        | ProviderOutcome::RouteUnavailable { .. } => Err(SummaryFailure::DispatchFailed),
    }
}

/// A pre-ingress credential preparation failure of the summary request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialFailure {
    /// The typed source declared the outage transient.
    pub transient: bool,
    /// Any provider ingress or work was observed.
    pub provider_reached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialRetry {
    /// Wait this long (cancellable), then call `credential_retry_after_wait`.
    RetryAfter(Duration),
    /// Settle the attempt failed with its authentic cause.
    GiveUp,
}

/// `call_with_credential_recovery` after failed attempt `attempt` (1-based)
/// at `elapsed` since the first: at most three attempts within 30 seconds,
/// backing off `attempt` seconds, the same request each time. Permanent
/// faults, observed provider work and a delivered tool call never retry.
pub fn credential_retry(
    attempt: u32,
    elapsed: Duration,
    failure: CredentialFailure,
    retry_allowed: bool,
) -> CredentialRetry {
    if !failure.transient
        || failure.provider_reached
        || !retry_allowed
        || attempt >= CREDENTIAL_PREPARE_MAX_ATTEMPTS
        || elapsed >= CREDENTIAL_PREPARE_RECOVERY
    {
        return CredentialRetry::GiveUp;
    }
    let left = CREDENTIAL_PREPARE_RECOVERY - elapsed;
    CredentialRetry::RetryAfter(left.min(Duration::from_secs(u64::from(attempt))))
}

/// After the backoff: retry only while the 30-second window is open.
pub fn credential_retry_after_wait(elapsed: Duration) -> bool {
    elapsed < CREDENTIAL_PREPARE_RECOVERY
}

/// The terminal receipt of a failed compaction attempt: one honest failed
/// row instead of a stuck "compressing" ghost.
pub fn failed_attempt_receipt(trigger: &str, failure: SummaryFailure) -> Value {
    json!({"status": "failed", "trigger": trigger, "outcomeReason": failure.code(),
           "summary": {"accepted": false, "failure": {"code": failure.code()}}})
}

/// One accepted checklist row (`packages/tofu-core-rs/src/tools_catalog`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecklistItem {
    pub content: String,
    /// `pending`, `in_progress`, `blocked` or `completed`.
    pub status: String,
}

/// The task's accepted checklist, including an explicitly empty one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChecklistSnapshot {
    pub items: Vec<ChecklistItem>,
    pub explanation: String,
}

impl ChecklistSnapshot {
    /// New writes: 24 items × 512 characters and a 2,048-character
    /// explanation; a restored legacy checkpoint may hold up to 144 rows.
    pub fn within_bounds(&self, restoring: bool) -> bool {
        let limit = if restoring {
            TODO_MAX_RESTORED_ITEMS
        } else {
            TODO_MAX_ITEMS
        };
        self.items.len() <= limit
            && self
                .items
                .iter()
                .all(|i| i.content.chars().count() <= TODO_MAX_CONTENT_CHARS)
            && self.explanation.chars().count() <= TODO_MAX_EXPLANATION_CHARS
    }

    /// `render_todo_snapshot(state, explanation_label=...)`.
    pub fn render(&self, explanation_label: &str) -> String {
        let lines: Vec<String> = self
            .items
            .iter()
            .map(|item| {
                let box_ = if item.status == "completed" {
                    "[x]"
                } else {
                    "[ ]"
                };
                let marker = match item.status.as_str() {
                    "in_progress" => " \u{23f3}",
                    "blocked" => " [blocked]",
                    _ => "",
                };
                format!("- {box_} {}{marker}", item.content)
            })
            .collect();
        let body = if lines.is_empty() {
            "The accepted todo list is empty.".to_string()
        } else {
            lines.join("\n")
        };
        if self.explanation.is_empty() {
            body
        } else {
            format!("{body}\n{explanation_label}: {}", self.explanation)
        }
    }

    /// The complete `active_checklist` envelope (`_snapshot_body` in `_envelope`).
    pub fn carrier_text(&self) -> String {
        let body = [
            CHECKLIST_HEADING.to_string(),
            "Accepted task progress preserved by the runtime. Restoration is not an update. \
             Status reports progress, not proof of success. Use only currently available tools \
             for any actual update."
                .to_string(),
            self.render("Progress explanation from the accepted todo update"),
        ]
        .join("\n");
        format!(
            "<!-- tofu-context:active_checklist:start -->\n<system-reminder>\n\
             [Context authority: workflow; source: task.todo_state]\n{body}\n</system-reminder>\n\
             <!-- tofu-context:active_checklist:end -->"
        )
    }

    /// An accepted todo result proves visibility (`_accepted_result`).
    fn accepted_result(&self, text: &str) -> bool {
        let Some((prefix, body)) = text.split_once('\n') else {
            return false;
        };
        (prefix.starts_with("Checklist ")
            || prefix == "todo_list load: current checklist (no state change)."
            || prefix == "todo_list lookup: current checklist (no state change).")
            && body == self.render("Explanation")
    }
}

/// `_evidence_scan` for carriers and direct todo results: whether the model
/// can see the complete current checklist in `messages`.
pub fn checklist_visible<M: std::borrow::Borrow<Message>>(
    messages: &[M],
    snapshot: &ChecklistSnapshot,
) -> bool {
    let carrier = snapshot.carrier_text();
    let mut open: Vec<(String, String)> = Vec::new();
    let mut visible = false;
    for message in messages {
        let message = message.borrow();
        match message.role {
            Role::Assistant => {
                open = message
                    .tool_calls
                    .iter()
                    .map(|c| (c.id.clone(), c.name.clone()))
                    .collect();
            }
            Role::User if message.content.matches(carrier.as_str()).count() == 1 => visible = true,
            Role::Tool => {
                let id = message.tool_call_id.as_deref().unwrap_or("");
                if let Some(position) = open.iter().position(|(call, _)| call == id) {
                    let (_, name) = open.remove(position);
                    if matches!(name.as_str(), "todo_write" | "todo_list")
                        && snapshot.accepted_result(&message.content)
                    {
                        visible = true;
                    }
                }
            }
            _ => {}
        }
    }
    visible
}

/// `restore_checklist_context`: append the complete current checklist as one
/// required user-role carrier when the visible history lost it. Never
/// truncated; only appends, so sent bytes stay identical. Call before every
/// final measurement (initial, after compaction, reactive retry).
pub fn restore_checklist<M: From<Message> + std::borrow::Borrow<Message>>(
    messages: &mut Vec<M>,
    snapshot: Option<&ChecklistSnapshot>,
) -> bool {
    let Some(snapshot) = snapshot else {
        return false;
    };
    if checklist_visible(messages, snapshot) {
        return false;
    }
    messages.push(M::from(Message::text(Role::User, snapshot.carrier_text())));
    true
}

/// A detached L1+L2 candidate. `source` is the live history it was planned
/// from and is never mutated; `l1_projection` is the deterministic L1 view
/// (the caller's transforms) from which `summarized` whole units were chosen.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionCandidate {
    pub source: Vec<Message>,
    pub l1_projection: Vec<Message>,
    /// Half-open range of `l1_projection` replaced by the summary.
    pub summarized: (usize, usize),
    /// Matching range of `source`: the original observations the summary
    /// reads and the archive stores.
    pub source_units: (usize, usize),
}

impl CompactionCandidate {
    /// The summary request reads original evidence, never L1 previews.
    pub fn summary_input(&self) -> &[Message] {
        &self.source[self.source_units.0..self.source_units.1]
    }

    /// The projected view with `summary` installed, the checklist carried.
    /// `None` when the summary is not a verified complete output.
    pub fn adoption(
        &self,
        summary: Result<String, SummaryFailure>,
        checklist: Option<&ChecklistSnapshot>,
    ) -> Result<PendingAdoption, SummaryFailure> {
        let summary = summary?;
        let (start, end) = self.summarized;
        let mut view = self.l1_projection[..start].to_vec();
        view.push(Message::text(Role::User, summary.clone()));
        view.extend_from_slice(&self.l1_projection[end..]);
        restore_checklist(&mut view, checklist);
        let archive = json!({
            "trigger": "compaction",
            "sourceMessageCount": self.source.len(),
            "summarizedSourceRange": [self.source_units.0, self.source_units.1],
            "summary": {"accepted": true, "complete": true, "text": summary},
        });
        Ok(PendingAdoption { view, archive })
    }
}

/// A verified candidate waiting for its archive's storage acknowledgement.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingAdoption {
    pub view: Vec<Message>,
    /// The payload the loop archives (`DurableStore`) before adopting.
    pub archive: Value,
}

impl PendingAdoption {
    /// Adopt only after an exact storage ack; any failure keeps the sources.
    /// `fits` is the re-measured candidate's admission (over-budget or
    /// uneconomic candidates are not adopted either).
    pub fn commit<E>(
        self,
        archived: Result<(), E>,
        fits: bool,
        live: &mut Vec<std::sync::Arc<Message>>,
    ) -> CompactionResult {
        if archived.is_err() || !fits {
            return CompactionResult::Kept { failure: None };
        }
        *live = self.view.into_iter().map(std::sync::Arc::new).collect();
        CompactionResult::Adopted
    }
}

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod tests;
