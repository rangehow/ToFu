//! Intent-stall nudge: the four-criterion classifier, its one-per-task
//! budget, the exact nudge message, and the `[END_TURN: …]` / `[SILENT]`
//! control-token hygiene of the delivered answer.
//!
//! Replaces, for the engine loop:
//! - `packages/tofu-core-rs/src/stream` (`parse_end_turn_reason`
//!   :96, `is_silent_turn` :117, `strip_silent_turn_marker` :143,
//!   `strip_end_turn_marker` :150, `build_stall_nudge_record` :180,
//!   `known_external_blocker` :239, `_uncovered_failure` :262, `_round_failed`
//!   :293, `_is_non_retryable` :318, `_awaiting_human` :337,
//!   `should_nudge_intent_stall` :375, `NUDGE_TEXT` :424),
//! - the call site `packages/tofu-core-rs/src/stream::
//!   _handle_intent_stall_nudge` (:189): checked after the commentary lane and
//!   before the output-contract lane, in the no-tool-call branch; on a nudge it
//!   appends the vetoed answer as an assistant prose row
//!   (`assistant_messages::append_assistant_prose_message` :45) and then the
//!   nudge as a user-role injection, and continues the loop,
//! - the live-text rule `packages/tofu-core-rs/src/engine::
//!   begin_live_text_paragraph` (:223): the vetoed answer stays the provisional
//!   answer and the next round's text starts a new paragraph after it,
//! - the delivered-answer hygiene of `packages/tofu-core-rs/src/engine::
//!   _strip_end_turn_control_token` (:1246).
//!
//! THE SHAPE: a tool round is rejected or errors and the model's next round
//! is prose only with zero tool calls. Every criterion reads structure (round
//! status, result metadata, tool-call count, rejection class, an explicit
//! closed-set end declaration); wording is never a criterion.
//!
//! Entry points: after a completed round with no tool calls, the loop calls
//! `stall_decision`; on `Nudge` it appends `assistant` then `nudge` to the
//! history, increments its nudge counter, extends its live text with
//! `paragraph_separator`, and issues another request. At settlement the
//! delivered content is `delivered_answer(live_text)`.
//!
//! Pure: no I/O. Depends only on `engine::types` and `crate::pyjson`.

use std::borrow::Cow;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::types::{Message, Role, ToolCall};
use crate::pyjson::py_blank;

/// `_intent_stall::END_TURN_MARKER`.
pub const END_TURN_MARKER: &str = "[END_TURN:";
/// `_intent_stall::END_TURN_AWAITING_HUMAN`.
pub const END_TURN_AWAITING_HUMAN: &str = "awaiting_human";
/// `_intent_stall::END_TURN_DONE`.
pub const END_TURN_DONE: &str = "done";
/// `_intent_stall::END_TURN_BLOCKED`.
pub const END_TURN_BLOCKED: &str = "blocked";
/// `_intent_stall::_VALID_END_REASONS`.
const VALID_END_REASONS: [&str; 3] = [END_TURN_AWAITING_HUMAN, END_TURN_DONE, END_TURN_BLOCKED];
/// `_intent_stall::SILENT_TURN_MARKER`.
pub const SILENT_TURN_MARKER: &str = "[SILENT]";

/// Human handoff tools that intentionally yield control to a human decision.
/// Includes current Rust tool names plus legacy names retained for replayed
/// projections and historical test fixtures.
const HUMAN_HANDOFF_TOOLS: [&str; 6] = [
    "ask_human",
    "ask_user_question",
    "request_approval",
    "request_user_decision",
    "ask_user",
    "request_human_input",
];
/// Round statuses `_awaiting_human` treats as a live handoff (D1b).
const LIVE_WAIT_STATUSES: [&str; 3] = ["awaiting_human", "awaiting_stdin", "pending_approval"];
/// `_intent_stall::_NON_RETRYABLE_MARKERS`.
const NON_RETRYABLE_MARKERS: [&str; 2] =
    ["is not a real tool", "not in the list of tools available"];
/// Round statuses `_round_failed` reads as failure.
const FAILED_STATUSES: [&str; 4] = ["rejected", "error", "failed", "timeout"];
/// Result badges `_round_failed` reads as failure.
const FAILED_BADGES: [&str; 4] = ["blocked", "error", "failed", "timeout"];
/// Rejection descriptor kind `known_external_blocker` reports.
const GIT_GUARD_KIND: &str = "git_guard";

/// Nudges per task: `_analyse::_handle_intent_stall_nudge`
/// (`if _stall_nudges >= 1: return None`, :208) and the chip's `'max': 1`
/// (`_intent_stall::build_stall_nudge_record`, :235).
pub const MAX_STALL_NUDGES: u32 = 1;

/// `_intent_stall::NUDGE_TEXT`, with `END_TURN_MARKER` expanded.
pub const NUDGE_TEXT: &str = concat!(
    "[SYSTEM: UNRESOLVED TOOL FAILURE]\n",
    "A previous tool call was rejected or failed, and no later tool result ",
    "has resolved that failure. This response contains no tool calls.\n\n",
    "Inspect the failure evidence before deciding the next action. A failed ",
    "command may already have executed and changed state; do not blindly ",
    "repeat side effects. If recovery is needed, use an appropriate tool, ",
    "adjusting invalid arguments or checking existing state first.\n",
    "If you are waiting on the user, or the task is genuinely finished or ",
    "blocked, end your turn with [END_TURN: awaiting_human], ",
    "[END_TURN: done] or [END_TURN: blocked] so this is not ",
    "mistaken for an interrupted turn."
);

/// Result badge carried on `ToolResultMeta` when a file-mutating tool succeeded
/// on disk (`is_error == false`) but appended compiler, syntax, or LSP `[error]`
/// diagnostics via `after_file_mutation`.
pub const DIAGNOSTIC_ERROR_BADGE: &str = "diagnostic_error";

/// Classifier reason when the final tool batch left unresolved post-edit
/// `[error]` diagnostics and the model tried to settle with prose only.
pub const REASON_DIAGNOSTIC_STALL: &str = "diagnostic_stall";

/// Targeted self-correction nudge injected once when a recent edit emitted
/// `[Diagnostics for …]` / `[LSP Diagnostics for …]` / `[LSP Cross-File Diagnostics …]`
/// `[error]` lines and the model stopped without fixing or verifying them.
pub const DIAGNOSTIC_NUDGE_TEXT: &str = concat!(
    "[SYSTEM: UNRESOLVED POST-EDIT DIAGNOSTICS]\n",
    "A recent file edit reported compiler, syntax, or LSP [error] diagnostics, ",
    "and no later tool call has resolved or verified them. This response contains no ",
    "tool calls.\n\n",
    "Inspect the diagnostic error(s) in the preceding tool output, fix the root cause ",
    "in the affected file(s), and run the narrowest relevant check/test to verify the fix.\n",
    "If you are waiting on the user, or the task is genuinely finished or ",
    "blocked, end your turn with [END_TURN: awaiting_human], ",
    "[END_TURN: done] or [END_TURN: blocked] so this is not ",
    "mistaken for an interrupted turn."
);

const FILE_MUTATION_TOOLS: [&str; 9] = [
    "write_file",
    "edit_file",
    "multi_edit",
    "apply_patch",
    "apply_diffs",
    "insert_contents",
    "managed_file_write",
    "code_symbols",
    "desktop_write_file",
];

const DIAGNOSTIC_BLOCK_HEADERS: [&str; 3] = [
    "[Diagnostics for ",
    "[LSP Diagnostics for ",
    "[LSP Cross-File Diagnostics ",
];

/// Exact protocol predicate matching post-edit `[error]` diagnostic blocks
/// emitted by `engine::tools::lsp::post_edit_instant_diagnostics`.
///
/// Returns `true` strictly for file-mutating tools whose output contains a
/// diagnostic section header followed by an indented `[error]` entry;
/// warning-only blocks (`[warning]`) and non-editing tools return `false`.
pub fn has_post_edit_diagnostic_error(tool_name: &str, output: &str) -> bool {
    if !FILE_MUTATION_TOOLS.contains(&tool_name) {
        return false;
    }
    let mut in_diag_block = false;
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if DIAGNOSTIC_BLOCK_HEADERS
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            in_diag_block = true;
            continue;
        }
        if in_diag_block {
            if line.starts_with("  ") {
                if line.contains("[error]") {
                    return true;
                }
            } else {
                in_diag_block = false;
            }
        }
    }
    false
}

/// The `should_nudge_intent_stall` reasons, spelled as Python returns them.
pub const REASON_INTENT_STALL: &str = "intent_stall";
pub const REASON_COORDINATOR_PLAN_STALL: &str = "coordinator_plan_stall";

/// Targeted nudge when a coordinator announced upcoming dispatch/delegation in
/// prose without invoking any tool (no prior tool failure occurred).
pub const COORDINATOR_PLAN_NUDGE_TEXT: &str = concat!(
    "[SYSTEM: ACTION REQUIRED — EXECUTE ANNOUNCED DISPATCH]\n",
    "Your previous reply described upcoming delegation or dispatch work in prose, ",
    "but emitted no tool calls.\n\n",
    "Invoke the concrete coordination/dispatch tool(s) now to perform the work ",
    "instead of only describing the plan. ",
    "If you are genuinely waiting on the user, or the task is finished or ",
    "blocked, end your turn with [END_TURN: awaiting_human], ",
    "[END_TURN: done] or [END_TURN: blocked] so this is not ",
    "mistaken for an interrupted turn."
);
pub const REASON_NO_CONTENT: &str = "no_content";
pub const REASON_HAS_TOOL_CALLS: &str = "has_tool_calls";
pub const REASON_AWAITING_HUMAN: &str = "awaiting_human";
pub const REASON_NO_TOOL_ROUNDS: &str = "no_tool_rounds";
pub const REASON_EXTERNAL_BLOCKER: &str = "external_blocker";
pub const REASON_PREV_TOOL_OK: &str = "prev_tool_ok";
pub const REASON_NON_RETRYABLE: &str = "non_retryable";
/// Rust-side label for the budget check; Python returns `None` from
/// `_handle_intent_stall_nudge` before classifying.
pub const REASON_BUDGET_EXHAUSTED: &str = "budget_exhausted";
/// Round end reason when a `finish_reason == "length"` reply exhausted
/// `max_tokens` during reasoning before emitting any text or tool call.
pub const REASON_EMPTY_LENGTH_TRUNCATION: &str = "empty_length_truncation";

/// Recovery prompt appended as a meta user turn when the provider truncates an
/// empty reply (`finish_reason == "length"`, zero tool calls, blank text).
pub const EMPTY_LENGTH_RECOVERY_TEXT: &str = concat!(
    "[SYSTEM: RESPONSE TRUNCATED AT MAX_TOKENS BEFORE ACTION]\n",
    "Your previous reply hit the provider max_tokens output limit during ",
    "internal reasoning before emitting any tool call or visible output.\n",
    "Keep reasoning brief and immediately emit a concrete tool call ",
    "(write_file, edit_file, or run_command) or a concise final answer."
);

/// Exact protocol marker emitted by `run_command` when a shell command hits its timeout.
pub const COMMAND_TIMED_OUT_MARKER: &str = "[Command timed out]";

/// True iff the model hit `finish_reason == "length"` with zero tool calls and
/// blank visible text (the provider truncated output inside reasoning before
/// emitting any action or answer).
pub fn is_empty_length_truncation(
    text: &str,
    tool_calls: &[ToolCall],
    finish_reason: &str,
) -> bool {
    finish_reason == "length" && tool_calls.is_empty() && py_blank(text)
}

/// True iff a settled `run_command` call failed with the exact `[Command timed out]`
/// protocol marker.
pub fn is_command_timeout_result(tool_name: &str, is_error: bool, result: &str) -> bool {
    tool_name == "run_command" && is_error && result.contains(COMMAND_TIMED_OUT_MARKER)
}

/// Crisp recovery hint appended to a timed-out `run_command` result so the
/// agent avoids burning another timeout retrying an offline or blocking command.
pub fn format_command_timeout_recovery_suffix() -> &'static str {
    "\n\n[SYSTEM: COMMAND TIMED OUT]\n\
     Avoid retrying the same blocking or network-bound command (this environment may be offline or waiting on stdin).\n\
     Inspect already-installed local tools/packages or bound the operation."
}

/// One result's metadata within a tool round (`toolRounds[].results[]`):
/// exactly the fields `_round_failed` and `_is_non_retryable` read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolResultMeta {
    /// `notRun`.
    pub not_run: bool,
    /// `badge`.
    pub badge: String,
    /// `type` (`"error"` marks an execution-layer error returned as content).
    pub result_type: String,
    /// `str(exitCode)`; `None` when absent or `None`. A numeric zero is `"0"`.
    pub exit_code: Option<String>,
    /// `rejected or _rejected` is truthy.
    pub rejected: bool,
    /// `reason or content`, as text.
    pub reason: String,
}

/// One tool round of the Turn, in append order (`task['toolRounds']`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolRoundOutcome {
    /// `tool or toolName`.
    pub tool_name: String,
    /// Model-batch identity (`tool_round_identity.execution_batch_keys`): the
    /// rounds of one provider response share it; a resumed attempt does not.
    pub batch: u64,
    /// `roundNum` (only carried into the chip record).
    pub round_num: Option<i64>,
    /// `status`.
    pub status: String,
    /// `str(_rejected)` when the round-level dispatcher descriptor is truthy.
    pub rejected: Option<String>,
    /// `tool_rejection_descriptor(entry)['kind']` (round or any result).
    pub rejection_kind: Option<String>,
    pub results: Vec<ToolResultMeta>,
}

/// What the loop knows when a round completed with no tool calls.
#[derive(Debug, Clone, Copy)]
pub struct StallInputs<'a> {
    /// The Turn's tool rounds so far, in append order.
    pub tool_rounds: &'a [ToolRoundOutcome],
    /// This round's assistant text (`assistant_msg['content']`).
    pub answer_text: &'a str,
    /// This round's tool calls (criterion B).
    pub answer_tool_calls: &'a [ToolCall],
    /// `task['_pendingHumanGuidance'] or task['pendingGuidanceId']` (D1c).
    pub pending_human_guidance: bool,
    /// `task['_intent_stall_nudge_count']`.
    pub nudges_used: u32,
    /// The 1-based round that just completed (for the chip anchor).
    pub round_num: i64,
    /// When true (e.g. a Coordinator turn with actionable work), a prose-only
    /// reply announcing future dispatch/delegation without calling any tool is
    /// nudged instead of settling silently.
    pub require_action_on_open_work: bool,
}

const PROSE_ACTION_PROMISE_MARKERS: &[&str] = &[
    "i will now ",
    "i'll now ",
    "next, i will ",
    "next i will ",
    "let me dispatch ",
    "let me delegate ",
    "i will dispatch ",
    "i will delegate ",
    "i'll dispatch ",
    "i'll delegate ",
    "接下来我将",
    "下面我将",
    "我现在派发",
    "我将派发",
    "我马上派发",
    "接下来派发",
];

fn promises_unexecuted_action(text: &str) -> bool {
    let lower = text.to_lowercase();
    PROSE_ACTION_PROMISE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// `build_stall_nudge_record`: the display-only chip of an injected nudge.
#[derive(Debug, Clone, PartialEq)]
pub struct StallNudgeRecord {
    /// `round_num + 2`: anchored to the round that CONSUMES the nudge.
    pub round: i64,
    pub tool: String,
    pub failed_round: Option<i64>,
    pub badge: String,
    pub prompt: &'static str,
    pub max: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StallDecision {
    /// Leave the stop alone; `reason` names the criterion that rejected it.
    Settle { reason: &'static str },
    /// Append `assistant`, then `nudge`, and issue another request.
    Nudge(Box<StallNudge>),
}

/// The rows a nudge appends, in order, and its chip record.
#[derive(Debug, Clone, PartialEq)]
pub struct StallNudge {
    /// The vetoed answer as an assistant prose row.
    pub assistant: Message,
    /// `NUDGE_TEXT` as a user-role injection.
    pub nudge: Message,
    pub record: StallNudgeRecord,
}

/// Every non-overlapping match of `\[END_TURN:[^\]]*\]`, as byte ranges.
fn end_turn_tokens(content: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(found) = content[pos..].find(END_TURN_MARKER) {
        let start = pos + found;
        let body = start + END_TURN_MARKER.len();
        let Some(close) = content[body..].find(']') else {
            break;
        };
        let end = body + close + 1;
        out.push((start, end));
        pos = end;
    }
    out
}

fn remove_end_turn_tokens(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut last = 0;
    for (start, end) in end_turn_tokens(content) {
        out.push_str(&content[last..start]);
        last = end;
    }
    out.push_str(&content[last..]);
    out
}

fn py_space(ch: char) -> bool {
    py_blank(ch.encode_utf8(&mut [0u8; 4]))
}

/// `parse_end_turn_reason`: the last complete closed-set declaration wins; an
/// unknown reason reads as no declaration.
pub fn parse_end_turn_reason(content: &str) -> Option<&'static str> {
    if !content.contains(END_TURN_MARKER) {
        return None;
    }
    let mut reason = None;
    for (start, end) in end_turn_tokens(content) {
        let candidate = content[start + END_TURN_MARKER.len()..end - 1]
            .trim_matches(py_space)
            .to_lowercase();
        if let Some(valid) = VALID_END_REASONS.iter().find(|r| **r == candidate) {
            reason = Some(*valid);
        }
    }
    reason
}

/// `is_silent_turn`: exactly a bare `[SILENT]` (END_TURN tokens and
/// whitespace aside).
pub fn is_silent_turn(content: &str) -> bool {
    if !content.contains(SILENT_TURN_MARKER) {
        return false;
    }
    py_blank(&remove_end_turn_tokens(content).replace(SILENT_TURN_MARKER, ""))
}

/// `strip_silent_turn_marker`.
pub fn strip_silent_turn_marker(content: &str) -> &str {
    if is_silent_turn(content) {
        ""
    } else {
        content
    }
}

/// `strip_end_turn_marker`: remove ANY `[END_TURN:…]` token (display hygiene
/// is total, unlike the closed-set reader), collapse `\n{3,}` to `\n\n`, and
/// strip trailing whitespace. Borrowed (unchanged) when no marker is present.
pub fn strip_end_turn_marker(content: &str) -> Cow<'_, str> {
    if !content.contains(END_TURN_MARKER) {
        return Cow::Borrowed(content);
    }
    let removed = remove_end_turn_tokens(content);
    let mut out = String::with_capacity(removed.len());
    let mut newlines = 0usize;
    for ch in removed.chars() {
        if ch == '\n' {
            newlines += 1;
            continue;
        }
        push_newlines(&mut out, newlines);
        newlines = 0;
        out.push(ch);
    }
    push_newlines(&mut out, newlines);
    Cow::Owned(out.trim_end_matches(py_space).to_string())
}

fn push_newlines(out: &mut String, count: usize) {
    out.push_str(&"\n".repeat(count.min(2)));
}

/// The settled answer: `_finalize::_strip_end_turn_control_token` applies
/// `strip_silent_turn_marker(strip_end_turn_marker(content))`.
pub fn delivered_answer(content: &str) -> Cow<'_, str> {
    match strip_end_turn_marker(content) {
        Cow::Borrowed(text) => Cow::Borrowed(strip_silent_turn_marker(text)),
        Cow::Owned(text) => Cow::Owned(strip_silent_turn_marker(&text).to_string()),
    }
}

/// `begin_live_text_paragraph` for one channel: the separator appended to the
/// live text after a nudge so the next round's text starts a new paragraph.
/// The provisional answer keeps it: if the nudged request then fails, the
/// delivered content is `<answer>\n\n`.
pub fn paragraph_separator(live: &str) -> &'static str {
    if live.is_empty() || live.ends_with("\n\n") {
        ""
    } else if live.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    }
}

/// The trailing run of rounds sharing the last round's batch identity.
fn final_batch(rounds: &[ToolRoundOutcome]) -> &[ToolRoundOutcome] {
    let Some(last) = rounds.last() else {
        return rounds;
    };
    let start = rounds
        .iter()
        .rposition(|round| round.batch != last.batch)
        .map_or(0, |index| index + 1);
    &rounds[start..]
}

/// `known_external_blocker`: a Git guard rejection in the final batch.
fn known_external_blocker(rounds: &[ToolRoundOutcome]) -> bool {
    final_batch(rounds)
        .iter()
        .any(|round| round.rejection_kind.as_deref() == Some(GIT_GUARD_KIND))
}

/// `_round_failed` (criterion A).
pub fn round_failed(round: &ToolRoundOutcome) -> bool {
    if FAILED_STATUSES.contains(&round.status.to_lowercase().as_str()) {
        return true;
    }
    round.results.iter().any(|result| {
        result.not_run
            || FAILED_BADGES.contains(&result.badge.to_lowercase().as_str())
            || result.result_type == "error"
            || result
                .exit_code
                .as_deref()
                .is_some_and(|code| !matches!(code, "" | "0" | "background"))
    })
}

/// `_uncovered_failure`: the last failing round of the final batch.
fn uncovered_failure(rounds: &[ToolRoundOutcome]) -> Option<&ToolRoundOutcome> {
    final_batch(rounds)
        .iter()
        .rev()
        .find(|round| round_failed(round))
}

/// True iff this round recorded an unresolved post-edit diagnostic `[error]`.
pub fn round_has_diagnostic_error(round: &ToolRoundOutcome) -> bool {
    round
        .results
        .iter()
        .any(|result| result.badge.eq_ignore_ascii_case(DIAGNOSTIC_ERROR_BADGE))
}

/// The last round in the final batch that reported an unresolved post-edit
/// diagnostic `[error]`.
fn uncovered_diagnostic_error(rounds: &[ToolRoundOutcome]) -> Option<&ToolRoundOutcome> {
    final_batch(rounds)
        .iter()
        .rev()
        .find(|round| round_has_diagnostic_error(round))
}

/// `_is_non_retryable` (criterion C).
fn is_non_retryable(round: &ToolRoundOutcome) -> bool {
    let reasons = round.results.iter().map(|result| result.reason.as_str());
    let blob = if round.rejected.is_some() || round.results.iter().any(|r| r.rejected) {
        let mut blob = round.rejected.clone().unwrap_or_default();
        blob.extend(reasons);
        blob
    } else {
        reasons.collect::<Vec<_>>().join(" ")
    };
    let low = blob.to_lowercase();
    NON_RETRYABLE_MARKERS
        .iter()
        .any(|marker| low.contains(marker))
}

/// `_awaiting_human` (criterion D). D1a (a handoff tool in this round's own
/// calls) is unreachable after criterion B and therefore not repeated here.
fn awaiting_human(inputs: &StallInputs<'_>) -> bool {
    inputs.tool_rounds.iter().any(|round| {
        HUMAN_HANDOFF_TOOLS.contains(&round.tool_name.as_str())
            || LIVE_WAIT_STATUSES.contains(&round.status.as_str())
    }) || inputs.pending_human_guidance
        || parse_end_turn_reason(inputs.answer_text).is_some()
}

/// `should_nudge_intent_stall`: `(should_nudge, reason)`, criteria in the
/// Python order (content, B, D, rounds, external blocker, A, C).
pub fn should_nudge_intent_stall(inputs: &StallInputs<'_>) -> (bool, &'static str) {
    if py_blank(inputs.answer_text) {
        return (false, REASON_NO_CONTENT);
    }
    if !inputs.answer_tool_calls.is_empty() {
        return (false, REASON_HAS_TOOL_CALLS);
    }
    if awaiting_human(inputs) {
        return (false, REASON_AWAITING_HUMAN);
    }
    if inputs.tool_rounds.is_empty() {
        if inputs.require_action_on_open_work && promises_unexecuted_action(inputs.answer_text) {
            return (true, REASON_COORDINATOR_PLAN_STALL);
        }
        return (false, REASON_NO_TOOL_ROUNDS);
    }
    if known_external_blocker(inputs.tool_rounds) {
        return (false, REASON_EXTERNAL_BLOCKER);
    }
    let Some(entry) = uncovered_failure(inputs.tool_rounds) else {
        if uncovered_diagnostic_error(inputs.tool_rounds).is_some() {
            return (true, REASON_DIAGNOSTIC_STALL);
        }
        if inputs.require_action_on_open_work && promises_unexecuted_action(inputs.answer_text) {
            return (true, REASON_COORDINATOR_PLAN_STALL);
        }
        return (false, REASON_PREV_TOOL_OK);
    };
    if is_non_retryable(entry) {
        return (false, REASON_NON_RETRYABLE);
    }
    (true, REASON_INTENT_STALL)
}

/// `build_stall_nudge_record`.
fn build_stall_nudge_record(inputs: &StallInputs<'_>, reason: &'static str) -> StallNudgeRecord {
    let (entry, prompt) = if reason == REASON_DIAGNOSTIC_STALL {
        (
            uncovered_diagnostic_error(inputs.tool_rounds),
            DIAGNOSTIC_NUDGE_TEXT,
        )
    } else if reason == REASON_COORDINATOR_PLAN_STALL {
        (None, COORDINATOR_PLAN_NUDGE_TEXT)
    } else {
        (uncovered_failure(inputs.tool_rounds), NUDGE_TEXT)
    };
    StallNudgeRecord {
        round: inputs.round_num + 2,
        tool: entry.map(|e| e.tool_name.clone()).unwrap_or_default(),
        failed_round: entry.and_then(|e| e.round_num),
        badge: entry
            .and_then(|e| e.results.first())
            .map(|r| r.badge.clone())
            .unwrap_or_default(),
        prompt,
        max: MAX_STALL_NUDGES,
    }
}

/// `_handle_intent_stall_nudge`: the budget, then the classifier.
pub fn stall_decision(inputs: &StallInputs<'_>) -> StallDecision {
    if inputs.nudges_used >= MAX_STALL_NUDGES {
        return StallDecision::Settle {
            reason: REASON_BUDGET_EXHAUSTED,
        };
    }
    match should_nudge_intent_stall(inputs) {
        (true, reason) => {
            let prompt = if reason == REASON_DIAGNOSTIC_STALL {
                DIAGNOSTIC_NUDGE_TEXT
            } else if reason == REASON_COORDINATOR_PLAN_STALL {
                COORDINATOR_PLAN_NUDGE_TEXT
            } else {
                NUDGE_TEXT
            };
            StallDecision::Nudge(Box::new(StallNudge {
                assistant: Message::text(Role::Assistant, inputs.answer_text),
                nudge: Message::text(Role::User, prompt),
                record: build_stall_nudge_record(inputs, reason),
            }))
        }
        (false, reason) => StallDecision::Settle { reason },
    }
}

/// Exact structural fingerprint of one settled tool call used for
/// zero-hyperparameter cycle and stall detection
/// (`(tool_name, canonical_args_sha256, is_error, optional result_sha256)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallFingerprint {
    pub tool_name: String,
    pub canonical_args_sha256: [u8; 32],
    pub is_error: bool,
    pub result_sha256: Option<[u8; 32]>,
}

impl ToolCallFingerprint {
    pub fn new(tool_name: impl Into<String>, arguments: &str, is_error: bool) -> Self {
        Self {
            tool_name: tool_name.into(),
            canonical_args_sha256: canonical_tool_args_sha256(arguments),
            is_error,
            result_sha256: None,
        }
    }

    pub fn with_result(
        tool_name: impl Into<String>,
        arguments: &str,
        is_error: bool,
        result: &str,
    ) -> Self {
        Self {
            tool_name: tool_name.into(),
            canonical_args_sha256: canonical_tool_args_sha256(arguments),
            is_error,
            result_sha256: Some(Sha256::digest(result.as_bytes()).into()),
        }
    }

    fn same_call_outcome(&self, other: &Self) -> bool {
        self.tool_name == other.tool_name
            && self.canonical_args_sha256 == other.canonical_args_sha256
            && self.is_error == other.is_error
    }

    fn same_call_and_result(&self, other: &Self) -> bool {
        self.same_call_outcome(other)
            && self.result_sha256.is_some()
            && self.result_sha256 == other.result_sha256
    }
}

/// Exact failing-cycle match detected at the tail of settled tool history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailingCycleMatch {
    /// Minimal cycle period (`1` = identical failing repeat, `2` = 2-cycle
    /// failing oscillation, `3` = 3-cycle failing oscillation).
    pub period: usize,
    /// Total consecutive full periods matching at the tail (`>= 2`).
    pub repetitions: usize,
    /// Ordered tool names participating in one period of the cycle.
    pub cycle_tools: Vec<String>,
}

/// Consecutive failures of the same tool producing byte-for-byte identical
/// error output even when arguments were tweaked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SameErrorStallMatch {
    pub tool_name: String,
    /// Total consecutive failing calls with identical error digest (`>= 2`).
    pub repetitions: usize,
}

/// Exact zero-information-gain succeeding cycle detected at the tail of
/// settled tool history (identical arguments AND identical result digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedundantCycleMatch {
    /// Minimal cycle period (`1`, `2`, or `3`).
    pub period: usize,
    /// Total consecutive full periods matching at the tail (`>= 2`).
    pub repetitions: usize,
    /// Ordered tool names participating in one period of the cycle.
    pub cycle_tools: Vec<String>,
}

/// Deterministic SHA-256 over canonicalized JSON arguments (with object keys
/// recursively sorted and length-prefixed so semantically identical calls with
/// different key order or whitespace hash identically). Non-JSON arguments fall
/// back to hashing the trimmed raw text.
pub fn canonical_tool_args_sha256(arguments: &str) -> [u8; 32] {
    fn hash_value(val: &Value, hasher: &mut Sha256) {
        match val {
            Value::Null => hasher.update(b"null"),
            Value::Bool(true) => hasher.update(b"true"),
            Value::Bool(false) => hasher.update(b"false"),
            Value::Number(n) => {
                hasher.update(b"num:");
                hasher.update(n.to_string().as_bytes());
            }
            Value::String(s) => {
                hasher.update(b"str:");
                hasher.update((s.len() as u64).to_be_bytes());
                hasher.update(s.as_bytes());
            }
            Value::Array(items) => {
                hasher.update(b"arr:[");
                hasher.update((items.len() as u64).to_be_bytes());
                for item in items {
                    hash_value(item, hasher);
                    hasher.update(b",");
                }
                hasher.update(b"]");
            }
            Value::Object(map) => {
                let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                keys.sort_unstable();
                hasher.update(b"obj:{");
                hasher.update((keys.len() as u64).to_be_bytes());
                for key in keys {
                    hasher.update((key.len() as u64).to_be_bytes());
                    hasher.update(key.as_bytes());
                    hasher.update(b":");
                    hash_value(&map[key], hasher);
                    hasher.update(b",");
                }
                hasher.update(b"}");
            }
        }
    }

    let mut hasher = Sha256::new();
    if let Ok(parsed) = serde_json::from_str::<Value>(arguments) {
        hasher.update(b"json:");
        hash_value(&parsed, &mut hasher);
    } else {
        hasher.update(b"raw:");
        hasher.update(arguments.trim().as_bytes());
    }
    hasher.finalize().into()
}

fn slice_matches_by(
    a: &[ToolCallFingerprint],
    b: &[ToolCallFingerprint],
    pred: impl Fn(&ToolCallFingerprint, &ToolCallFingerprint) -> bool,
) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(lhs, rhs)| pred(lhs, rhs))
}

/// Detect an exact structural failing cycle of minimal period `1`, `2`, or `3`
/// at the tail of `history`.
///
/// A cycle matches iff the trailing `2 * p` calls form an exact repeat `C · C`
/// on `(tool_name, canonical_args_sha256, is_error)` where every call in `C`
/// failed (`is_error == true`). Any intervening succeeding tool call or changed
/// argument breaks the cycle immediately (zero false positives on edit-retest
/// progress).
pub fn detect_failing_cycle(history: &[ToolCallFingerprint]) -> Option<FailingCycleMatch> {
    let n = history.len();
    if n < 2 || !history[n - 1].is_error {
        return None;
    }
    for period in 1usize..=3 {
        if n < 2 * period {
            continue;
        }
        let cycle = &history[n - period..n];
        if !cycle.iter().all(|entry| entry.is_error) {
            continue;
        }
        if !slice_matches_by(
            &history[n - 2 * period..n - period],
            cycle,
            ToolCallFingerprint::same_call_outcome,
        ) {
            continue;
        }
        let mut repetitions = 2usize;
        let mut cursor = n - 2 * period;
        while cursor >= period
            && slice_matches_by(
                &history[cursor - period..cursor],
                cycle,
                ToolCallFingerprint::same_call_outcome,
            )
        {
            repetitions += 1;
            cursor -= period;
        }
        return Some(FailingCycleMatch {
            period,
            repetitions,
            cycle_tools: cycle.iter().map(|entry| entry.tool_name.clone()).collect(),
        });
    }
    None
}

/// Detect consecutive failures of the same tool that produce byte-for-byte
/// identical error output (`result_sha256`), even if arguments were slightly
/// tweaked. Any intervening edit, different tool, succeeding call, or changed
/// error output resets the streak immediately (zero hyperparameters).
pub fn detect_same_error_stall(history: &[ToolCallFingerprint]) -> Option<SameErrorStallMatch> {
    let last = history.last()?;
    if !last.is_error {
        return None;
    }
    let last_digest = last.result_sha256?;
    let mut repetitions = 1usize;
    for entry in history[..history.len() - 1].iter().rev() {
        if entry.is_error
            && entry.tool_name == last.tool_name
            && entry.result_sha256 == Some(last_digest)
        {
            repetitions += 1;
        } else {
            break;
        }
    }
    (repetitions >= 2).then(|| SameErrorStallMatch {
        tool_name: last.tool_name.clone(),
        repetitions,
    })
}

/// Detect an exact zero-information-gain succeeding cycle of minimal period
/// `1`, `2`, or `3` at the tail of `history`.
///
/// Matches iff the trailing `2 * p` calls form an exact repeat `C · C` where
/// every call succeeded (`!is_error`), recorded a `result_sha256`, and matched
/// on `(tool_name, canonical_args_sha256, result_sha256)`. Any changing output
/// (e.g. polling) or intervening edit/other call breaks the cycle immediately.
pub fn detect_redundant_cycle(history: &[ToolCallFingerprint]) -> Option<RedundantCycleMatch> {
    let n = history.len();
    if n < 2 || history[n - 1].is_error || history[n - 1].result_sha256.is_none() {
        return None;
    }
    for period in 1usize..=3 {
        if n < 2 * period {
            continue;
        }
        let cycle = &history[n - period..n];
        if !cycle
            .iter()
            .all(|entry| !entry.is_error && entry.result_sha256.is_some())
        {
            continue;
        }
        if !slice_matches_by(
            &history[n - 2 * period..n - period],
            cycle,
            ToolCallFingerprint::same_call_and_result,
        ) {
            continue;
        }
        let mut repetitions = 2usize;
        let mut cursor = n - 2 * period;
        while cursor >= period
            && slice_matches_by(
                &history[cursor - period..cursor],
                cycle,
                ToolCallFingerprint::same_call_and_result,
            )
        {
            repetitions += 1;
            cursor -= period;
        }
        return Some(RedundantCycleMatch {
            period,
            repetitions,
            cycle_tools: cycle.iter().map(|entry| entry.tool_name.clone()).collect(),
        });
    }
    None
}

/// Crisp, actionable recovery suffix appended to a failing tool result when
/// [`detect_failing_cycle`] catches a verbatim failing repeat or oscillation.
pub fn format_failing_cycle_recovery_suffix(cycle: &FailingCycleMatch) -> String {
    if cycle.period == 1 {
        let tool = cycle
            .cycle_tools
            .first()
            .map(String::as_str)
            .unwrap_or("tool");
        format!(
            "\n\n[SYSTEM: REPEATED FAILING CALL DETECTED]\n\
             The exact same `{tool}` call has failed {} times in a row with identical arguments.\n\
             Stop repeating this call: inspect the root error above, verify actual workspace state, or switch strategy.",
            cycle.repetitions
        )
    } else {
        let chain = cycle.cycle_tools.join(" -> ");
        format!(
            "\n\n[SYSTEM: FAILING TOOL CYCLE DETECTED]\n\
             The exact {}-step failing sequence ({chain}) has repeated {} times with identical arguments.\n\
             Break the loop: inspect the root error above, check current workspace state, and change your arguments or strategy.",
            cycle.period, cycle.repetitions
        )
    }
}

/// Crisp recovery suffix appended when consecutive calls to the same tool fail
/// with byte-for-byte identical error output despite tweaked arguments.
pub fn format_same_error_stall_recovery_suffix(stall: &SameErrorStallMatch) -> String {
    format!(
        "\n\n[SYSTEM: REPEATED IDENTICAL ERROR DETECTED]\n\
         Consecutive `{}` calls ({} in a row) failed with the exact same error output.\n\
         Your argument tweak did not change the failure mode: stop repeating this approach, inspect actual workspace/environment state, and switch strategy.",
        stall.tool_name, stall.repetitions
    )
}

/// Crisp recovery suffix appended when [`detect_redundant_cycle`] catches
/// identical succeeding tool calls returning identical output with zero new information.
pub fn format_redundant_cycle_recovery_suffix(cycle: &RedundantCycleMatch) -> String {
    if cycle.period == 1 {
        let tool = cycle
            .cycle_tools
            .first()
            .map(String::as_str)
            .unwrap_or("tool");
        format!(
            "\n\n[SYSTEM: REDUNDANT TOOL CALL DETECTED]\n\
             The exact same `{tool}` call returned identical output {} times in a row with no intervening state change.\n\
             Stop repeating this probe: apply your changes directly (`edit_file`/`write_file`) or change strategy.",
            cycle.repetitions
        )
    } else {
        let chain = cycle.cycle_tools.join(" -> ");
        format!(
            "\n\n[SYSTEM: REDUNDANT TOOL CYCLE DETECTED]\n\
             The exact {}-step sequence ({chain}) returned identical outputs {} times in a row with no intervening state change.\n\
             Break the read-only loop: write or edit the required workspace deliverable directly or switch strategy.",
            cycle.period, cycle.repetitions
        )
    }
}

#[cfg(test)]
#[path = "intent_stall_tests.rs"]
mod tests;

#[cfg(test)]
mod wave6_tests {
    use super::*;

    fn fp_res(name: &str, args: &str, err: bool, res: &str) -> ToolCallFingerprint {
        ToolCallFingerprint::with_result(name, args, err, res)
    }

    #[test]
    fn empty_length_truncation_matches_only_blank_length_without_tools() {
        assert!(is_empty_length_truncation("", &[], "length"));
        assert!(is_empty_length_truncation("   \n\t ", &[], "length"));
        assert!(!is_empty_length_truncation("partial answer", &[], "length"));
        assert!(!is_empty_length_truncation("", &[], "stop"));
        let tc = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a"}"#.into(),
        };
        assert!(!is_empty_length_truncation("", &[tc], "length"));
    }

    #[test]
    fn same_error_stall_catches_tweaked_args_with_identical_failure_and_ignores_progress() {
        let tweaked_timeout = vec![
            fp_res(
                "run_command",
                r#"{"command":"pip install numpy pydantic"}"#,
                true,
                "[Command timed out]\n[Terminated by signal 15]",
            ),
            fp_res(
                "run_command",
                r#"{"command":"pip install pydantic numpy"}"#,
                true,
                "[Command timed out]\n[Terminated by signal 15]",
            ),
        ];
        assert_eq!(detect_failing_cycle(&tweaked_timeout), None);
        let stall = detect_same_error_stall(&tweaked_timeout).expect("identical error stall");
        assert_eq!(stall.tool_name, "run_command");
        assert_eq!(stall.repetitions, 2);
        assert!(format_same_error_stall_recovery_suffix(&stall)
            .contains("REPEATED IDENTICAL ERROR DETECTED"));

        // Intervening edit breaks the streak (zero false positives on edit-retest).
        let edit_between = vec![
            fp_res(
                "run_command",
                r#"{"command":"pytest"}"#,
                true,
                "AssertionError",
            ),
            fp_res("edit_file", r#"{"path":"a.py"}"#, false, "applied 1"),
            fp_res(
                "run_command",
                r#"{"command":"pytest"}"#,
                true,
                "AssertionError",
            ),
        ];
        assert_eq!(detect_same_error_stall(&edit_between), None);

        // Changed error output breaks the streak.
        let different_error = vec![
            fp_res("run_command", r#"{"command":"cmd1"}"#, true, "error A"),
            fp_res("run_command", r#"{"command":"cmd2"}"#, true, "error B"),
        ];
        assert_eq!(detect_same_error_stall(&different_error), None);
    }

    #[test]
    fn redundant_cycle_catches_zero_info_repeats_and_ignores_polling_or_edits() {
        let p1 = vec![
            fp_res(
                "run_command",
                r#"{"command":"ls -la"}"#,
                false,
                "a.py\nb.py\n",
            ),
            fp_res(
                "run_command",
                r#"{"command":"ls -la"}"#,
                false,
                "a.py\nb.py\n",
            ),
        ];
        let hit1 = detect_redundant_cycle(&p1).expect("period-1 redundant repeat");
        assert_eq!(hit1.period, 1);
        assert_eq!(hit1.repetitions, 2);
        assert!(
            format_redundant_cycle_recovery_suffix(&hit1).contains("REDUNDANT TOOL CALL DETECTED")
        );

        let p2 = vec![
            fp_res("read_file", r#"{"path":"a.py"}"#, false, "line1"),
            fp_res("run_command", r#"{"command":"echo x"}"#, false, "x\n"),
            fp_res("read_file", r#"{"path":"a.py"}"#, false, "line1"),
            fp_res("run_command", r#"{"command":"echo x"}"#, false, "x\n"),
        ];
        let hit2 = detect_redundant_cycle(&p2).expect("period-2 redundant oscillation");
        assert_eq!(hit2.period, 2);
        assert_eq!(hit2.repetitions, 2);
        assert!(
            format_redundant_cycle_recovery_suffix(&hit2).contains("REDUNDANT TOOL CYCLE DETECTED")
        );

        // Polling whose output changes MUST NOT trigger.
        let polling_progress = vec![
            fp_res(
                "run_command",
                r#"{"command":"status"}"#,
                false,
                "building 50%",
            ),
            fp_res(
                "run_command",
                r#"{"command":"status"}"#,
                false,
                "building 100%",
            ),
        ];
        assert_eq!(detect_redundant_cycle(&polling_progress), None);

        // Intervening edit breaks the cycle.
        let edit_retest = vec![
            fp_res("run_command", r#"{"command":"pytest"}"#, false, "2 passed"),
            fp_res("edit_file", r#"{"path":"a.py"}"#, false, "applied 1"),
            fp_res("run_command", r#"{"command":"pytest"}"#, false, "2 passed"),
        ];
        assert_eq!(detect_redundant_cycle(&edit_retest), None);
    }

    #[test]
    fn command_timeout_marker_matches_only_timed_out_run_command() {
        assert!(is_command_timeout_result(
            "run_command",
            true,
            "[Command timed out]\n[Terminated by signal 15]"
        ));
        assert!(!is_command_timeout_result(
            "run_command",
            false,
            "[Command timed out]"
        ));
        assert!(!is_command_timeout_result(
            "read_file",
            true,
            "[Command timed out]"
        ));
        assert!(format_command_timeout_recovery_suffix().contains("COMMAND TIMED OUT"));
    }
}
