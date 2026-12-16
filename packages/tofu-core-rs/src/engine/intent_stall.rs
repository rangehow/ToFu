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

/// `_intent_stall::_HUMAN_HANDOFF_TOOLS`.
const HUMAN_HANDOFF_TOOLS: [&str; 2] = ["ask_user", "request_human_input"];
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

/// The `should_nudge_intent_stall` reasons, spelled as Python returns them.
pub const REASON_INTENT_STALL: &str = "intent_stall";
pub const REASON_COORDINATOR_PLAN_STALL: &str = "coordinator_plan_stall";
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
fn build_stall_nudge_record(inputs: &StallInputs<'_>) -> StallNudgeRecord {
    let entry = uncovered_failure(inputs.tool_rounds);
    StallNudgeRecord {
        round: inputs.round_num + 2,
        tool: entry.map(|e| e.tool_name.clone()).unwrap_or_default(),
        failed_round: entry.and_then(|e| e.round_num),
        badge: entry
            .and_then(|e| e.results.first())
            .map(|r| r.badge.clone())
            .unwrap_or_default(),
        prompt: NUDGE_TEXT,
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
        (true, _) => StallDecision::Nudge(Box::new(StallNudge {
            assistant: Message::text(Role::Assistant, inputs.answer_text),
            nudge: Message::text(Role::User, NUDGE_TEXT),
            record: build_stall_nudge_record(inputs),
        })),
        (false, reason) => StallDecision::Settle { reason },
    }
}

/// Exact structural fingerprint of one settled tool call used for
/// zero-hyperparameter failing-cycle detection (`(tool_name, canonical_args_sha256, is_error)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallFingerprint {
    pub tool_name: String,
    pub canonical_args_sha256: [u8; 32],
    pub is_error: bool,
}

impl ToolCallFingerprint {
    pub fn new(tool_name: impl Into<String>, arguments: &str, is_error: bool) -> Self {
        Self {
            tool_name: tool_name.into(),
            canonical_args_sha256: canonical_tool_args_sha256(arguments),
            is_error,
        }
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
        if &history[n - 2 * period..n - period] != cycle {
            continue;
        }
        let mut repetitions = 2usize;
        let mut cursor = n - 2 * period;
        while cursor >= period && &history[cursor - period..cursor] == cycle {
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

#[cfg(test)]
#[path = "intent_stall_tests.rs"]
mod tests;
