//! Stable-segment normalization applied before client projection patches.
//!
//! Responsibility: mirror the application/Sidecar patch-target contract
//! (`packages/tofu-core-utils/src/turn_projection.rs`) at the
//! one boundary where the authority applies an authenticated producer patch:
//! producers diff against the stable-segment read, so the locked storage
//! document must cross the same normalization before the delta is applied —
//! otherwise positional `segments[i]` operations cannot resolve (the 2026-09-16
//! tofudb cutover wedge: every structural `turn.event.record` failed closed
//! with `database_protocol_error`).
//!
//! Entry point: [`stabilize_for_patch`]. Dependencies: serde_json only; the
//! patch machinery itself lives in `turn_projection_patch.rs`. File-change
//! sidecars share normalization with settled-turn assembly: nested patches
//! must address the same derived object on both sides of the revision lock.
//!
//! Deliberate scope boundary: this ports only the segment-level invariants
//! (validation, note dedup, terminal-block sync, narrated-mirror drop, stable
//! block ids). Document-level cosmetic normalizers of the Python entry point
//! (sidecar blockId assignment, legacy route-snapshot inference, compacted
//! tool-result mirroring) do not change which patch operations resolve and are
//! TODO(native-parity) if stored-byte parity with the legacy authority is ever
//! required. States that would need full finished-turn segment assembly
//! (missing/invalid `segments`, or uncovered tool rounds on terminal
//! projections) fail closed with `database_integrity`. Valid running projections
//! use the same recoverable normalization as the producer:
//! missing live tool blocks are reconstructed from their durable rounds under
//! the revision lock, matching the producer and emitting the repair in replay.

use serde_json::{Map, Value};
use std::io;

const SEGMENT_TYPES: [&str; 4] = ["text", "thinking", "tool_use", "system_note"];
const RESUMABLE_STATUSES: [&str; 2] = ["interrupted", "truncated"];
const LIVE_ROUND_STATUSES: [&str; 7] = [
    "queued",
    "running",
    "searching",
    "executing",
    "pending_approval",
    "awaiting_human",
    "awaiting_stdin",
];
const SYNTHETIC_INBOX_MARKERS: [&str; 5] = [
    "_inboxInject",
    "_peerInject",
    "_userSteerInject",
    "_stallNudge",
    "_programSynthetic",
];
const MAX_EXECUTION_ID_CHARS: usize = 256;
const MAX_LLM_ROUND_TEXT_CHARS: usize = 64;
use crate::generated_system_note_vocabulary::{NOTE_ACTIONS, NOTE_KINDS};

fn integrity(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Python truthiness for JSON values (False/None/0/""/[]/{} are falsy).
fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64() != Some(0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn text_of(projection: &Map<String, Value>, field: &str) -> String {
    projection
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// Port of `_valid_segments`: every item must be an object of a known segment
/// type; text/thinking/system_note require a string `text`, tool_use requires
/// an object `result`. `None` (invalid) means the producer base would have
/// required finished-turn assembly, which this authority does not reproduce.
fn valid_segments(value: Option<&Value>) -> Option<Vec<Map<String, Value>>> {
    let Value::Array(items) = value? else {
        return None;
    };
    let mut segments = Vec::with_capacity(items.len());
    for item in items {
        let segment = item.as_object()?.clone();
        let segment_type = segment.get("type").and_then(Value::as_str)?;
        if !SEGMENT_TYPES.contains(&segment_type) {
            return None;
        }
        if matches!(segment_type, "text" | "thinking" | "system_note") {
            segment.get("text").and_then(Value::as_str)?;
        } else if !segment.get("result").is_some_and(Value::is_object) {
            return None;
        }
        segments.push(segment);
    }
    Some(segments)
}

/// Port of `_preserved_notes`: salvage display-only notes with their defaults.
pub(crate) fn preserved_notes(value: Option<&Value>) -> Vec<Map<String, Value>> {
    let mut notes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let Some(Value::Array(items)) = value else {
        return notes;
    };
    for item in items {
        let Some(note) = item.as_object() else {
            continue;
        };
        if note.get("type").and_then(Value::as_str) != Some("system_note") {
            continue;
        }
        if note.get("text").and_then(Value::as_str).is_none() {
            continue;
        }
        let mut note = note.clone();
        if !note
            .get("noteKind")
            .and_then(Value::as_str)
            .is_some_and(|kind| NOTE_KINDS.contains(&kind))
        {
            note.insert(
                "noteKind".to_owned(),
                Value::String("system-intervention".to_owned()),
            );
        }
        if !note
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| NOTE_ACTIONS.contains(&action))
        {
            note.insert("action".to_owned(), Value::String("prompt".to_owned()));
        }
        let identity = note
            .get("blockId")
            .and_then(Value::as_str)
            .filter(|identity| !identity.is_empty());
        if let Some(identity) = identity {
            if !seen.insert(identity.to_owned()) {
                continue;
            }
        }
        notes.push(note);
    }
    notes
}

/// Port of `_segments_missing_tool_round`: one-directional coverage check.
/// A round with a real `toolCallId` and no covering `tool_use` segment id
/// needs live tool-block assembly from the durable round evidence.
fn segments_missing_tool_round(
    segments: &[Map<String, Value>],
    tool_rounds: Option<&Value>,
) -> bool {
    let Some(Value::Array(rounds)) = tool_rounds else {
        return false;
    };
    if rounds.is_empty() {
        return false;
    }
    let mut covered: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for segment in segments {
        if segment.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let call_id = segment
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !call_id.is_empty() {
            *covered.entry(call_id.to_owned()).or_default() += 1;
        }
    }
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for round in rounds {
        let Some(round) = round.as_object() else {
            continue;
        };
        if SYNTHETIC_INBOX_MARKERS
            .iter()
            .any(|marker| json_truthy(round.get(*marker)))
        {
            continue;
        }
        let call_id = round
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if call_id.is_empty() {
            continue;
        }
        let occurrence = seen.entry(call_id.to_owned()).or_default();
        *occurrence += 1;
        if *occurrence > covered.get(call_id).copied().unwrap_or(0) {
            return true;
        }
    }
    false
}

/// Port of `_live_content_already_narrated`: only the latest non-terminal
/// narration can own the current accumulator text, and only while running.
fn live_content_already_narrated(
    segments: &[Map<String, Value>],
    content: &str,
    status: &str,
) -> bool {
    if status != "running" || content.trim().is_empty() {
        return false;
    }
    for segment in segments.iter().rev() {
        if segment.get("type").and_then(Value::as_str) == Some("text")
            && !json_truthy(segment.get("terminal"))
            && !json_truthy(segment.get("deliverable"))
        {
            return segment.get("text").and_then(Value::as_str).map(str::trim)
                == Some(content.trim());
        }
    }
    false
}

/// Port of `_synchronize_terminal_blocks`: ensure exactly one terminal text
/// deliverable (placeholder for non-human actors) and mirror the current
/// content/thinking into the terminal blocks.
fn synchronize_terminal_blocks(
    segments: &mut Vec<Map<String, Value>>,
    content: &str,
    thinking: &str,
    actor: &str,
    status: &str,
    ensure_assistant_text_placeholder: bool,
) {
    let terminal_text_index = (0..segments.len()).rev().find(|index| {
        segments[*index].get("type").and_then(Value::as_str) == Some("text")
            && (json_truthy(segments[*index].get("terminal"))
                || json_truthy(segments[*index].get("deliverable")))
    });
    let mut terminal_text_index = terminal_text_index;
    if terminal_text_index.is_none()
        && (!content.is_empty() || (ensure_assistant_text_placeholder && actor != "human"))
        && !live_content_already_narrated(segments, content, status)
    {
        segments.push(Map::from_iter([
            ("type".to_owned(), Value::String("text".to_owned())),
            (
                "blockId".to_owned(),
                Value::String("text:terminal".to_owned()),
            ),
            ("text".to_owned(), Value::String(content.to_owned())),
            ("deliverable".to_owned(), Value::Bool(true)),
            ("terminal".to_owned(), Value::Bool(true)),
        ]));
        terminal_text_index = Some(segments.len() - 1);
    }
    if let Some(index) = terminal_text_index {
        let terminal_text = &mut segments[index];
        terminal_text.insert("text".to_owned(), Value::String(content.to_owned()));
        terminal_text.insert("deliverable".to_owned(), Value::Bool(true));
        terminal_text.insert("terminal".to_owned(), Value::Bool(true));
        if RESUMABLE_STATUSES.contains(&status) {
            terminal_text.insert("resumable".to_owned(), Value::Bool(true));
        } else {
            terminal_text.remove("resumable");
        }
    }
    let terminal_thinking_index = (0..segments.len()).rev().find(|index| {
        segments[*index].get("type").and_then(Value::as_str) == Some("thinking")
            && json_truthy(segments[*index].get("terminal"))
    });
    if let Some(index) = terminal_thinking_index {
        segments[index].insert("text".to_owned(), Value::String(thinking.to_owned()));
    } else if !thinking.is_empty() {
        let thinking_segment = Map::from_iter([
            ("type".to_owned(), Value::String("thinking".to_owned())),
            (
                "blockId".to_owned(),
                Value::String("thinking:terminal".to_owned()),
            ),
            ("text".to_owned(), Value::String(thinking.to_owned())),
            ("deliverable".to_owned(), Value::Bool(false)),
            ("terminal".to_owned(), Value::Bool(true)),
        ]);
        match terminal_text_index {
            None => segments.push(thinking_segment),
            Some(index) => segments.insert(index, thinking_segment),
        }
    }
}

/// Port of `_drop_narrated_live_terminal_mirror`: an existing terminal mirror
/// that duplicates live narration is removed (running turns only).
fn drop_narrated_live_terminal_mirror(
    segments: Vec<Map<String, Value>>,
    content: &str,
    status: &str,
) -> Vec<Map<String, Value>> {
    if !live_content_already_narrated(segments.as_slice(), content, status) {
        return segments;
    }
    segments
        .into_iter()
        .filter(|segment| {
            !(segment.get("type").and_then(Value::as_str) == Some("text")
                && (json_truthy(segment.get("terminal"))
                    || json_truthy(segment.get("deliverable"))))
        })
        .collect()
}

/// Port of `_fallback_block_id` for segments without a declared identity.
fn fallback_block_id(segment: &Map<String, Value>, position: usize) -> String {
    let segment_type = segment
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("text");
    if segment_type == "tool_use" {
        let call_id = segment
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !call_id.is_empty() {
            return format!("tool:{call_id}");
        }
    }
    if json_truthy(segment.get("terminal")) {
        return format!("{segment_type}:terminal");
    }
    if let Some(llm_round) = segment.get("llmRound").and_then(Value::as_u64) {
        let attempt_id = segment.get("attemptId").and_then(Value::as_str);
        let task_id = segment.get("taskId").and_then(Value::as_str);
        let scope = attempt_id.or(task_id).unwrap_or("");
        let prefix = if scope.is_empty() {
            String::new()
        } else {
            format!("attempt-{scope}:")
        };
        return format!("{segment_type}:{prefix}llm-{llm_round}");
    }
    format!("{segment_type}:legacy-{position}")
}

/// Port of `_stable_block_ids` (no sidecar reservations on this boundary):
/// keep declared block ids, derive fallback ids, disambiguate repeats with
/// the `~n` suffix, and retire the `_round` mirror from stored documents.
fn stable_block_ids(segments: Vec<Map<String, Value>>) -> Vec<Value> {
    let mut claimed: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut normalized = Vec::with_capacity(segments.len());
    for (position, mut segment) in segments.into_iter().enumerate() {
        let preferred = segment
            .get("blockId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|declared| !declared.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_block_id(&segment, position));
        let occurrence = claimed.entry(preferred.clone()).or_default();
        *occurrence += 1;
        let block_id = if *occurrence == 1 {
            preferred
        } else {
            format!("{preferred}~{occurrence}")
        };
        segment.insert("blockId".to_owned(), Value::String(block_id));
        segment.remove("_round");
        normalized.push(Value::Object(segment));
    }
    normalized
}

/// Mirror the producer's file sidecar before patching or settled assembly.
/// Preserve explicit fields; derive legacy files only when no object exists.
pub(crate) fn normalize_file_changes(projection: &mut Map<String, Value>) {
    if !projection.get("fileChanges").is_some_and(Value::is_object) {
        let Some(files) = projection
            .get("modifiedFileList")
            .and_then(Value::as_array)
            .filter(|files| !files.is_empty())
        else {
            return;
        };
        let count = projection
            .get("modifiedFiles")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let sidecar = serde_json::json!({"count": count.max(files.len() as u64), "files": files});
        projection.insert("fileChanges".into(), sidecar);
    }
    let Some(sidecar) = projection
        .get_mut("fileChanges")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if sidecar
        .get("blockId")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        sidecar.insert("blockId".into(), Value::String("file-changes".into()));
    }
    sidecar
        .entry("state")
        .or_insert_with(|| Value::String("applied".into()));
}

/// Normalize one locked storage projection to the producer patch baseline.
///
/// Returns the normalized document; the caller compares it with the stored
/// document to decide whether the committed replay patch must be rebuilt
/// from the raw wire base (normalization delta) or may reuse the client's
/// validated patch verbatim.
pub(crate) fn stabilize_for_patch(
    previous: &Map<String, Value>,
    actor: &str,
    status: &str,
) -> io::Result<Map<String, Value>> {
    let fields = stable_fields(previous, actor, status)?;
    let mut projection = previous.clone();
    fields.apply_to(&mut projection);
    Ok(projection)
}

/// Whether [`stabilize_for_patch`] would return `projection` unchanged.
pub(crate) fn is_stable_for_patch(
    projection: &Map<String, Value>,
    actor: &str,
    status: &str,
) -> bool {
    stable_fields(projection, actor, status).is_ok_and(|fields| fields.unchanged_in(projection))
}

/// The only two top-level fields stabilization writes, derived from a borrowed
/// projection. Every other field of the stable view is the stored value, so a
/// caller can test or apply the normalization without copying the whole Turn.
pub(crate) struct StableFields {
    file_changes: Option<Value>,
    segments: Value,
}

impl StableFields {
    pub(crate) fn unchanged_in(&self, projection: &Map<String, Value>) -> bool {
        projection.get("fileChanges") == self.file_changes.as_ref()
            && projection.get("segments") == Some(&self.segments)
    }

    pub(crate) fn apply_to(self, projection: &mut Map<String, Value>) {
        self.apply_to_measured(projection, None);
    }

    /// `apply_to`, advancing the projection's exact encoded length if known.
    pub(crate) fn apply_to_measured(
        self,
        projection: &mut Map<String, Value>,
        mut encoded_bytes: Option<usize>,
    ) -> Option<usize> {
        use crate::turn_projection_patch::insert_measured;
        if let Some(file_changes) = self.file_changes {
            encoded_bytes = insert_measured(projection, encoded_bytes, "fileChanges", file_changes);
        }
        insert_measured(projection, encoded_bytes, "segments", self.segments)
    }
}

fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn identity_text(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => number.to_string(),
        _ => return String::new(),
    };
    let trimmed: String = raw.trim().chars().take(MAX_EXECUTION_ID_CHARS).collect();
    if trimmed.starts_with("@dispatching:") {
        String::new()
    } else {
        trimmed
    }
}

fn execution_identity(value: &Map<String, Value>) -> (String, String) {
    let pick = |primary: &str, legacy: &str| {
        let primary_val = value.get(primary);
        identity_text(if json_truthy(primary_val) {
            primary_val
        } else {
            value.get(legacy)
        })
    };
    (pick("attemptId", "_attemptId"), pick("taskId", "_taskId"))
}

fn execution_llm_round(value: &Map<String, Value>) -> Option<Value> {
    match value.get("llmRound") {
        Some(raw @ Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Some(raw.clone())
        }
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            (!trimmed.is_empty() && trimmed.chars().count() <= MAX_LLM_ROUND_TEXT_CHARS)
                .then(|| Value::String(trimmed.to_owned()))
        }
        _ => None,
    }
}

fn round_block_suffix(round: &Map<String, Value>, position: usize) -> String {
    let (attempt_id, task_id) = execution_identity(round);
    let scope = if attempt_id.is_empty() {
        task_id
    } else {
        attempt_id
    };
    let prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("attempt-{scope}:")
    };
    if let Some(llm_round) = execution_llm_round(round) {
        return format!("{prefix}llm-{}", scalar_string(&llm_round));
    }
    match round.get("roundNum") {
        None | Some(Value::Null) => format!("{prefix}legacy-{position}"),
        Some(number) => format!("{prefix}round-{}", scalar_string(number)),
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BaseKey {
    llm: bool,
    scope: String,
    ident: String,
}

type BatchKey = (BaseKey, usize);

fn execution_batch_key(value: &Map<String, Value>, position: usize) -> BaseKey {
    let (attempt_id, task_id) = execution_identity(value);
    let scope = if attempt_id.is_empty() {
        task_id
    } else {
        attempt_id
    };
    match execution_llm_round(value) {
        Some(Value::String(text)) => BaseKey {
            llm: true,
            scope,
            ident: format!("s{text}"),
        },
        Some(number) => BaseKey {
            llm: true,
            scope,
            ident: format!("i{}", scalar_string(&number)),
        },
        None => BaseKey {
            llm: false,
            scope,
            ident: position.to_string(),
        },
    }
}

fn strict_int(value: Option<&Value>) -> Option<i128> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        _ => None,
    }
}

fn round_number(value: &Map<String, Value>) -> Option<i128> {
    let mut raw = value.get("roundNum");
    if raw.is_none_or(Value::is_null) {
        if let Some(Value::Object(round)) = value.get("_round") {
            raw = round.get("roundNum");
        }
    }
    strict_int(raw)
}

fn is_tool_carrier(value: &Map<String, Value>) -> bool {
    value.get("type").and_then(Value::as_str) == Some("tool_use")
        || json_truthy(value.get("toolCallId"))
}

/// Only visible rounds advance a batch. Keep archive positions for legacy block IDs.
fn execution_batch_keys(values: &[Value]) -> Vec<(usize, &Map<String, Value>, BatchKey)> {
    let mut occurrence_counts: std::collections::HashMap<BaseKey, usize> =
        std::collections::HashMap::new();
    let mut keys = Vec::with_capacity(values.len());
    let mut previous_base: Option<BaseKey> = None;
    let mut previous_value: Option<&Map<String, Value>> = None;
    let mut current_key: Option<BatchKey> = None;
    let mut current_has_tool = false;
    for (position, raw_value) in values.iter().enumerate() {
        let Some(value) = raw_value.as_object() else {
            continue;
        };
        if SYNTHETIC_INBOX_MARKERS
            .iter()
            .any(|field| json_truthy(value.get(*field)))
        {
            continue;
        }
        let base = execution_batch_key(value, position);
        let (attempt_id, task_id) = execution_identity(value);
        let unscoped = attempt_id.is_empty() && task_id.is_empty();
        let mut starts_new_occurrence =
            current_key.is_none() || previous_base.as_ref() != Some(&base);
        if !starts_new_occurrence && unscoped {
            if let Some(previous) = previous_value {
                let previous_round = round_number(previous);
                let current_round = round_number(value);
                let counter_restarted =
                    matches!((previous_round, current_round), (Some(p), Some(c)) if c <= p);
                let prose_after_tools = current_has_tool
                    && matches!(
                        value.get("type").and_then(Value::as_str),
                        Some("text" | "thinking")
                    )
                    && !json_truthy(value.get("terminal"));
                let round_prose_after_tools = current_has_tool
                    && (json_truthy(value.get("assistantContent"))
                        || json_truthy(value.get("thinking")));
                starts_new_occurrence =
                    counter_restarted || prose_after_tools || round_prose_after_tools;
            }
        }
        if starts_new_occurrence {
            let counter = occurrence_counts.entry(base.clone()).or_insert(0);
            current_key = Some((base.clone(), *counter));
            *counter += 1;
            current_has_tool = false;
        }
        keys.push((
            position,
            value,
            current_key
                .clone()
                .expect("initialized by the first visible row"),
        ));
        current_has_tool = current_has_tool || is_tool_carrier(value);
        previous_base = Some(base);
        previous_value = Some(value);
    }
    keys
}

fn identity_fields(segment: &mut Map<String, Value>, attempt_id: &str, task_id: &str) {
    if !attempt_id.is_empty() {
        segment.insert("attemptId".to_owned(), Value::String(attempt_id.to_owned()));
    }
    if !task_id.is_empty() {
        segment.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    }
}

fn prose_segment(
    kind: &str,
    text: &str,
    block_id: String,
    llm_round: &Option<Value>,
) -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), Value::String(kind.to_owned())),
        ("text".to_owned(), Value::String(text.to_owned())),
        ("blockId".to_owned(), Value::String(block_id)),
        ("deliverable".to_owned(), Value::Bool(false)),
        (
            "llmRound".to_owned(),
            llm_round.clone().unwrap_or(Value::Null),
        ),
    ])
}

/// Port of `_build_round_segments`: emit pre-tool thinking and assistant
/// narration stamped on the first round of an execution batch before its
/// `tool_use` block, keeping exact parity with `tofu-sql-authority`.
fn build_round_segments(
    round: &Map<String, Value>,
    index: usize,
    batch_key: &BatchKey,
    new_batch: bool,
) -> (Vec<Map<String, Value>>, bool) {
    let llm_round = execution_llm_round(round);
    let mut segments = Vec::new();
    let mut batch_emitted_prose = false;
    if new_batch {
        let mut block_suffix = round_block_suffix(round, index);
        if batch_key.1 != 0 {
            block_suffix.push_str(&format!(":occurrence-{}", batch_key.1));
        }
        let (attempt_id, task_id) = execution_identity(round);
        let think = round.get("thinking").and_then(Value::as_str).unwrap_or("");
        if !think.is_empty() {
            let mut segment = prose_segment(
                "thinking",
                think,
                format!("thinking:{block_suffix}"),
                &llm_round,
            );
            identity_fields(&mut segment, &attempt_id, &task_id);
            if let Some(signature) = round
                .get("thinkingSignature")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                segment.insert("signature".to_owned(), Value::String(signature.to_owned()));
            }
            segments.push(segment);
        }
        let assistant = round
            .get("assistantContent")
            .and_then(Value::as_str)
            .unwrap_or("");
        let model_assistant = round
            .get("assistantModelContent")
            .and_then(Value::as_str)
            .unwrap_or(assistant);
        if !model_assistant.is_empty() && assistant.is_empty() {
            let mut segment = prose_segment("text", "", format!("text:{block_suffix}"), &llm_round);
            segment.insert(
                "modelText".to_owned(),
                Value::String(model_assistant.to_owned()),
            );
            identity_fields(&mut segment, &attempt_id, &task_id);
            segments.push(segment);
        }
        if !assistant.is_empty() {
            let mut segment = prose_segment(
                "text",
                assistant,
                format!("text:{block_suffix}"),
                &llm_round,
            );
            if !model_assistant.is_empty() {
                segment.insert(
                    "modelText".to_owned(),
                    Value::String(model_assistant.to_owned()),
                );
            }
            identity_fields(&mut segment, &attempt_id, &task_id);
            segments.push(segment);
        }
        batch_emitted_prose = !think.is_empty() || !assistant.is_empty();
    }
    let block = crate::turn::visible_tool_segment(round, index);
    segments.push(
        block
            .as_object()
            .expect("visible_tool_segment always returns a JSON object")
            .clone(),
    );
    (segments, batch_emitted_prose)
}

/// Port of `assemble_segments` (`tofu-sql-authority/src/ops/turns/segments.rs`):
/// emit each batch's pre-tool thinking/narration and tool blocks in chronological
/// order, placing current terminal thinking/content AFTER settled tools and
/// splicing it BEFORE a trailing live tool batch only when that batch has no
/// stamped pre-tool prose of its own.
fn assemble_segments(content: &str, thinking: &str, rounds: &[Value]) -> Vec<Map<String, Value>> {
    let mut segments: Vec<Map<String, Value>> = Vec::new();
    let mut previous_batch_key: Option<&BatchKey> = None;
    let ordered_batch_keys = execution_batch_keys(rounds);
    let mut trailing_first_tool: Option<usize> = None;
    let mut trailing_batch_live = false;
    let mut trailing_batch_prose = false;
    for (index, round, batch_key) in &ordered_batch_keys {
        let new_batch = previous_batch_key != Some(batch_key);
        if new_batch {
            previous_batch_key = Some(batch_key);
        }
        let (round_segments, batch_emitted_prose) =
            build_round_segments(round, *index, batch_key, new_batch);
        segments.extend(round_segments);
        if new_batch {
            trailing_first_tool = Some(segments.len() - 1);
            trailing_batch_live = false;
            trailing_batch_prose = batch_emitted_prose;
        }
        if round
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| LIVE_ROUND_STATUSES.contains(&status))
        {
            trailing_batch_live = true;
        }
    }
    let mut terminal_segments = Vec::new();
    if !thinking.is_empty() {
        terminal_segments.push(Map::from_iter([
            ("type".to_owned(), Value::String("thinking".to_owned())),
            (
                "blockId".to_owned(),
                Value::String("thinking:terminal".to_owned()),
            ),
            ("text".to_owned(), Value::String(thinking.to_owned())),
            ("deliverable".to_owned(), Value::Bool(false)),
            ("terminal".to_owned(), Value::Bool(true)),
        ]));
    }
    if !content.is_empty() {
        terminal_segments.push(Map::from_iter([
            ("type".to_owned(), Value::String("text".to_owned())),
            (
                "blockId".to_owned(),
                Value::String("text:terminal".to_owned()),
            ),
            ("text".to_owned(), Value::String(content.to_owned())),
            ("deliverable".to_owned(), Value::Bool(true)),
            ("terminal".to_owned(), Value::Bool(true)),
        ]));
    }
    match trailing_first_tool {
        Some(insert_at)
            if !terminal_segments.is_empty() && trailing_batch_live && !trailing_batch_prose =>
        {
            segments.splice(insert_at..insert_at, terminal_segments);
        }
        _ => segments.extend(terminal_segments),
    }
    segments
}

fn merge_preserved_notes(segments: &mut Vec<Map<String, Value>>, notes: Vec<Map<String, Value>>) {
    for note in notes {
        let round = note.get("llmRound").and_then(Value::as_i64);
        let scope = note
            .get("attemptId")
            .and_then(Value::as_str)
            .or_else(|| note.get("taskId").and_then(Value::as_str))
            .unwrap_or("");
        let position = segments
            .iter()
            .position(|segment| {
                json_truthy(segment.get("terminal"))
                    || (round
                        .zip(segment.get("llmRound").and_then(Value::as_i64))
                        .is_some_and(|(note_round, seg_round)| seg_round > note_round)
                        && (scope.is_empty()
                            || segment
                                .get("attemptId")
                                .and_then(Value::as_str)
                                .or_else(|| segment.get("taskId").and_then(Value::as_str))
                                == Some(scope)))
            })
            .unwrap_or(segments.len());
        segments.insert(position, note);
    }
}

fn has_non_note_segments(segments: &[Map<String, Value>]) -> bool {
    segments
        .iter()
        .any(|segment| segment.get("type").and_then(Value::as_str) != Some("system_note"))
}

pub(crate) fn stable_fields(
    projection: &Map<String, Value>,
    actor: &str,
    status: &str,
) -> io::Result<StableFields> {
    stable_fields_inner(projection, actor, status, false)
}

/// Normalize an unattested whole-document replacement (the resident engine
/// emits `content`/`thinking`/`toolRounds` without `segments`) using full
/// segment assembly when `segments` is absent, empty, or missing tool rounds.
pub(crate) fn normalize_unattested_projection_fields(
    projection: &Map<String, Value>,
    actor: &str,
    status: &str,
) -> StableFields {
    stable_fields_inner(projection, actor, status, true)
        .expect("full assembly normalization is infallible")
}

fn stable_fields_inner(
    projection: &Map<String, Value>,
    actor: &str,
    status: &str,
    allow_full_assembly: bool,
) -> io::Result<StableFields> {
    // normalize_file_changes reads and writes only these keys; it never removes one.
    let mut sidecar = Map::new();
    for key in ["fileChanges", "modifiedFileList", "modifiedFiles"] {
        if let Some(value) = projection.get(key) {
            sidecar.insert(key.to_owned(), value.clone());
        }
    }
    normalize_file_changes(&mut sidecar);
    let file_changes = sidecar.remove("fileChanges");
    let raw_segments = projection.get("segments");
    let notes = preserved_notes(raw_segments);
    let content = text_of(projection, "content");
    let thinking = text_of(projection, "thinking");
    let rounds = projection
        .get("toolRounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut segments = match valid_segments(raw_segments) {
        None => {
            if !allow_full_assembly {
                return Err(integrity(
                    "stored turn projection segments require full assembly",
                ));
            }
            let mut assembled = assemble_segments(&content, &thinking, rounds);
            merge_preserved_notes(&mut assembled, notes);
            assembled
        }
        Some(mut segments) => {
            // System-note identity dedup mirrors the producer boundary: keep the
            // first occurrence of each declared blockId, with note defaults applied.
            if !notes.is_empty() {
                let notes_by_id: std::collections::HashMap<&str, &Map<String, Value>> = notes
                    .iter()
                    .filter_map(|note| {
                        note.get("blockId")
                            .and_then(Value::as_str)
                            .map(|identity| (identity, note))
                    })
                    .collect();
                let mut seen_notes = std::collections::HashSet::new();
                let mut deduped = Vec::with_capacity(segments.len());
                for mut item in segments {
                    if item.get("type").and_then(Value::as_str) == Some("system_note") {
                        let identity = item
                            .get("blockId")
                            .and_then(Value::as_str)
                            .filter(|identity| !identity.is_empty());
                        if let Some(identity) = identity {
                            if !seen_notes.insert(identity.to_owned()) {
                                continue;
                            }
                            if let Some(note) = notes_by_id.get(identity) {
                                item = (*note).clone();
                            }
                        }
                    }
                    deduped.push(item);
                }
                segments = deduped;
            }
            if segments_missing_tool_round(&segments, projection.get("toolRounds")) {
                if !has_non_note_segments(&segments) {
                    // Mirror the SQL authority for both running and terminal
                    // turns: when no prior prose/tool timeline exists yet,
                    // assemble the full round timeline so settled tool rounds
                    // and their pre-tool narration precede terminal
                    // thinking/content, while an un-narrated trailing live
                    // tool batch keeps its live narration prefix before the
                    // tool block. Exception: a patch base's stored segment
                    // list is the exact base a stable-attested producer patch
                    // was indexed against, so assembling an empty list here
                    // would renumber its paths (a `segments[0]` text set would
                    // land on the synthesized tool block instead of the
                    // producer's new text segment). Keep an empty stored list
                    // verbatim for patch bases; seal/read synthesis still
                    // materializes the missing tool blocks at settlement, and
                    // unattested whole-document replacements still assemble.
                    if allow_full_assembly || !segments.is_empty() {
                        let mut assembled = assemble_segments(&content, &thinking, rounds);
                        merge_preserved_notes(&mut assembled, notes);
                        segments = assembled;
                    }
                } else {
                    // Incremental repair (running or terminal): preserve
                    // existing segments in order, materialize the live prose
                    // prefix before newly uncovered tool blocks, and append
                    // missing tool segments without rejecting the Turn.
                    synchronize_terminal_blocks(
                        &mut segments,
                        &content,
                        &thinking,
                        actor,
                        status,
                        false,
                    );
                    let mut covered = std::collections::HashMap::<String, usize>::new();
                    for segment in &segments {
                        if segment.get("type").and_then(Value::as_str) == Some("tool_use") {
                            if let Some(id) = segment.get("id").and_then(Value::as_str) {
                                *covered.entry(id.trim().to_owned()).or_default() += 1;
                            }
                        }
                    }
                    let mut seen = std::collections::HashMap::<String, usize>::new();
                    for (position, round) in rounds.iter().enumerate() {
                        let Some(round) = round.as_object() else {
                            continue;
                        };
                        if SYNTHETIC_INBOX_MARKERS
                            .iter()
                            .any(|field| json_truthy(round.get(*field)))
                        {
                            continue;
                        }
                        let id = round
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        if id.is_empty() {
                            continue;
                        }
                        let occurrence = seen.entry(id.to_owned()).or_default();
                        *occurrence += 1;
                        if *occurrence > covered.get(id).copied().unwrap_or(0) {
                            let Value::Object(block) =
                                crate::turn::visible_tool_segment(round, position)
                            else {
                                return Err(integrity(
                                    "visible tool segment must be a JSON object",
                                ));
                            };
                            segments.push(block);
                            *covered.entry(id.to_owned()).or_default() += 1;
                        }
                    }
                }
            }
            segments
        }
    };
    synchronize_terminal_blocks(&mut segments, &content, &thinking, actor, status, true);
    let segments = drop_narrated_live_terminal_mirror(segments, &content, status);
    Ok(StableFields {
        file_changes,
        segments: Value::Array(stable_block_ids(segments)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn empty_live_projection() -> Map<String, Value> {
        json!({"content": "", "thinking": "", "segments": [], "toolRounds": []})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn legacy_file_sidecar_is_a_valid_nested_patch_base_and_replay_is_complete() {
        let mut raw = empty_live_projection();
        raw.insert(
            "modifiedFileList".into(),
            json!([{"path":"answer.txt","added":1}]),
        );
        raw.insert("modifiedFiles".into(), json!(3));
        let stable = stabilize_for_patch(&raw, "assistant", "running").unwrap();
        assert_eq!(
            stable["fileChanges"],
            json!({"blockId":"file-changes","state":"applied",
            "count":3,"files":[{"path":"answer.txt","added":1}]})
        );
        assert!(!raw.contains_key("fileChanges"));
        let patch = json!({"version":1,"baseRevision":18,"targetRevision":19,"operations":[
            {"op":"set","path":["fileChanges","taskId"],"value":"flow-root"}]})
        .as_object()
        .unwrap()
        .clone();
        assert!(crate::turn_projection_patch::apply_projection_patch(Some(&raw), &patch).is_err());
        let next =
            crate::turn_projection_patch::apply_projection_patch(Some(&stable), &patch).unwrap();
        let replay =
            crate::turn_projection_patch::build_projection_patch(&raw, &next, 18, 19).unwrap();
        assert_eq!(
            crate::turn_projection_patch::apply_projection_patch(Some(&raw), &replay).unwrap(),
            next
        );
        assert_eq!(next["fileChanges"]["taskId"], "flow-root");
    }

    #[test]
    fn declared_file_sidecar_keeps_its_state_identity_and_files() {
        let mut value = empty_live_projection();
        let sidecar = json!({"blockId":"files:owned","state":"reverted","count":0,"files":[]});
        value.insert("fileChanges".into(), sidecar.clone());
        value.insert("modifiedFileList".into(), json!([{"path":"stale.txt"}]));
        assert_eq!(
            stabilize_for_patch(&value, "assistant", "running").unwrap()["fileChanges"],
            sidecar
        );
    }

    #[test]
    fn empty_live_projection_grows_the_terminal_seed() {
        let stabilized =
            stabilize_for_patch(&empty_live_projection(), "assistant", "pending").unwrap();
        assert_eq!(
            stabilized["segments"],
            json!([{
                "type": "text",
                "blockId": "text:terminal",
                "text": "",
                "deliverable": true,
                "terminal": true,
            }])
        );
    }

    #[test]
    fn contract_note_kinds_survive_projection_normalization() {
        for kind in NOTE_KINDS {
            let note = json!({"type": "system_note", "blockId": "note",
                "noteKind": kind, "text": "reviewed", "action": "stop"});
            let notes = preserved_notes(Some(&json!([note])));
            assert_eq!(notes[0]["noteKind"], json!(kind));
        }
    }

    #[test]
    fn terminal_seed_is_idempotent() {
        let once = stabilize_for_patch(&empty_live_projection(), "assistant", "running").unwrap();
        let twice = stabilize_for_patch(&once, "assistant", "running").unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn terminal_blocks_track_content_and_thinking() {
        let projection = json!({
            "content": "answer",
            "thinking": "reason",
            "segments": [],
            "toolRounds": [],
        })
        .as_object()
        .unwrap()
        .clone();
        let stabilized = stabilize_for_patch(&projection, "assistant", "running").unwrap();
        assert_eq!(
            stabilized["segments"],
            json!([
                {
                    "type": "thinking",
                    "blockId": "thinking:terminal",
                    "text": "reason",
                    "deliverable": false,
                    "terminal": true,
                },
                {
                    "type": "text",
                    "blockId": "text:terminal",
                    "text": "answer",
                    "deliverable": true,
                    "terminal": true,
                },
            ])
        );
    }

    #[test]
    fn human_turns_get_no_placeholder_seed() {
        let stabilized =
            stabilize_for_patch(&empty_live_projection(), "human", "completed").unwrap();
        assert_eq!(stabilized["segments"], json!([]));
    }

    #[test]
    fn uncovered_terminal_tool_rounds_synthesize_in_chronological_order() {
        let projection = json!({
            "content": "",
            "thinking": "",
            "segments": [],
            "toolRounds": [{"toolCallId": "call-1"}],
        })
        .as_object()
        .unwrap()
        .clone();
        // Full assembly is the unattested-replacement path; a patch base
        // must never renumber the producer's stored segments (see
        // stable_fields_inner).
        let mut stabilized = projection.clone();
        normalize_unattested_projection_fields(&projection, "assistant", "completed")
            .apply_to(&mut stabilized);
        let segments = stabilized["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0]["type"], "tool_use");
        assert_eq!(segments[0]["id"], "call-1");
        assert_eq!(segments[1]["blockId"], "text:terminal");
    }

    #[test]
    fn continued_live_rounds_repair_prefix_and_duplicate_ids_idempotently() {
        let projection = json!({
            "content": "prefix", "thinking": "reasoning",
            "segments": [{"type":"system_note", "blockId":"note", "text":"keep"},
                {"type":"tool_use", "id":"same", "blockId":"original", "result":{"content":"first"}}],
            "toolRounds": [
                {"toolCallId":"same", "toolContent":"first"},
                {"toolCallId":"same", "toolName":"read", "toolArgs":"{}", "toolContent":"second", "status":"completed", "attemptId":"resumed", "llmRound":2},
                {"toolCallId":"synthetic", "_inboxInject":true},
                {"toolCallId":"third", "toolContent":"third"}
            ]
        }).as_object().unwrap().clone();
        let normalized = stabilize_for_patch(&projection, "assistant", "running").unwrap();
        let blocks = normalized["segments"].as_array().unwrap();
        assert_eq!(blocks[0]["blockId"], "note");
        assert_eq!(blocks[1]["blockId"], "original");
        let tools: Vec<_> = blocks.iter().filter(|v| v["type"] == "tool_use").collect();
        assert_eq!(tools.len(), 3);
        // Synthesized tool segments stay thin: rich `toolContent` lives once on
        // `toolRounds` and is resolved by call identity rather than duplicated.
        assert!(tools[1]["result"].get("content").is_none());
        assert_eq!(normalized["toolRounds"][1]["toolContent"], "second");
        assert_eq!(tools[1]["attemptId"], "resumed");
        let prefix = blocks.iter().position(|v| v["text"] == "prefix").unwrap();
        let appended = blocks
            .iter()
            .position(|v| v["id"] == "same" && v["blockId"] != "original")
            .unwrap();
        assert!(prefix < appended);
        assert_eq!(normalized["toolRounds"], projection["toolRounds"]);
        assert_eq!(
            stabilize_for_patch(&normalized, "assistant", "running").unwrap(),
            normalized
        );
    }

    #[test]
    fn covered_tool_rounds_pass_through() {
        let projection = json!({
            "content": "",
            "thinking": "",
            "segments": [{
                "type": "tool_use",
                "id": "call-1",
                "blockId": "tool:call-1",
                "result": {"content": "ok", "status": "completed"},
            }],
            "toolRounds": [{"toolCallId": "call-1"}],
        })
        .as_object()
        .unwrap()
        .clone();
        let stabilized = stabilize_for_patch(&projection, "assistant", "running").unwrap();
        let segments = stabilized["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0]["blockId"], "tool:call-1");
        assert_eq!(segments[1]["blockId"], "text:terminal");
    }

    #[test]
    fn duplicate_terminal_mirror_is_dropped_while_narrated() {
        let projection = json!({
            "content": "same prose",
            "thinking": "",
            "segments": [
                {"type": "text", "blockId": "text:1", "text": "same prose"},
                {
                    "type": "text",
                    "blockId": "text:terminal",
                    "text": "same prose",
                    "deliverable": true,
                    "terminal": true,
                },
            ],
            "toolRounds": [],
        })
        .as_object()
        .unwrap()
        .clone();
        let stabilized = stabilize_for_patch(&projection, "assistant", "running").unwrap();
        assert_eq!(
            stabilized["segments"],
            json!([{"type": "text", "blockId": "text:1", "text": "same prose"}])
        );
    }

    #[test]
    fn resumable_status_marks_the_terminal_block() {
        let stabilized =
            stabilize_for_patch(&empty_live_projection(), "assistant", "interrupted").unwrap();
        assert_eq!(stabilized["segments"][0]["resumable"], json!(true));
    }

    /// Event recording tests and applies the normalization from borrowed
    /// fields instead of a copied Turn; that is exact only while the stable
    /// view differs from its input in `fileChanges`/`segments` alone.
    #[test]
    fn terminal_projection_synthesizes_missing_tool_segments_from_rounds() {
        let projection = json!({
            "content": "done",
            "thinking": "",
            "segments": [],
            "toolRounds": [{"toolCallId": "call_1", "toolName": "read_files", "status": "completed"}]
        })
        .as_object()
        .unwrap()
        .clone();
        // Same boundary as above: terminal synthesis from rounds is the
        // unattested/seal assembly path, not the stable patch base.
        let fields = normalize_unattested_projection_fields(&projection, "assistant", "completed");
        let Value::Array(segments) = &fields.segments else {
            panic!("segments must be an array: {:?}", fields.segments);
        };
        assert!(
            segments
                .iter()
                .any(|segment| segment["type"] == "tool_use" && segment["id"] == "call_1"),
            "terminal projection must synthesize the missing tool block: {segments:?}"
        );
    }

    #[test]
    fn borrowed_stable_fields_reproduce_the_stable_view() {
        let cases = [
            empty_live_projection(),
            stabilize_for_patch(&empty_live_projection(), "assistant", "running").unwrap(),
            json!({"content": "c", "thinking": "t", "segments": [
                {"type": "system_note", "text": "n", "blockId": "note"},
                {"type": "system_note", "text": "m", "blockId": "note"},
                {"type": "text", "text": "y", "llmRound": 2, "_round": 1},
                {"type": "tool_use", "id": "call_1", "result": {"content": "r"}}],
                "toolRounds": [{"toolCallId": "call_1"}],
                "modifiedFileList": ["a.rs"], "modifiedFiles": 3, "other": {"k": 1}})
            .as_object()
            .unwrap()
            .clone(),
            json!({"content": "", "segments": [], "fileChanges": null, "modifiedFileList": []})
                .as_object()
                .unwrap()
                .clone(),
            json!({"content": "x", "segments": [], "fileChanges": {"files": []}})
                .as_object()
                .unwrap()
                .clone(),
        ];
        for (actor, status) in [
            ("assistant", "running"),
            ("human", "completed"),
            ("assistant", "interrupted"),
        ] {
            for projection in &cases {
                let stable = stabilize_for_patch(projection, actor, status).unwrap();
                let fields = stable_fields(projection, actor, status).unwrap();
                assert_eq!(fields.unchanged_in(projection), stable == *projection);
                assert_eq!(
                    is_stable_for_patch(projection, actor, status),
                    stable == *projection
                );
                let mut applied = projection.clone();
                fields.apply_to(&mut applied);
                assert_eq!(applied, stable);
                let untouched = |map: &Map<String, Value>| {
                    let mut map = map.clone();
                    map.remove("fileChanges");
                    map.remove("segments");
                    map
                };
                assert_eq!(untouched(&stable), untouched(projection));
                assert!(is_stable_for_patch(&stable, actor, status));
            }
        }
        let missing = json!({"content": ""}).as_object().unwrap().clone();
        assert!(stable_fields(&missing, "assistant", "running").is_err());
        assert!(!is_stable_for_patch(&missing, "assistant", "running"));
    }

    #[test]
    fn archived_turn_segments_match_visible_batches() {
        let cases: Map<String, Value> = serde_json::from_str(include_str!(
            "../../../tests/fixtures/archived_turn_segments.json"
        ))
        .unwrap();
        for (name, case) in cases {
            let projection = case["projection"].as_object().unwrap();
            let status = case["status"].as_str().unwrap();
            let stable = normalize_unattested_projection_fields(projection, "assistant", status);
            let segments = stable.segments.as_array().unwrap();
            let ids: Vec<_> = segments.iter().map(|s| &s["blockId"]).collect();
            assert_eq!(json!(ids), case["blockIds"], "{name}");
        }
    }

    #[test]
    fn multi_round_turn_orders_completed_tools_and_narration_before_terminal_answer() {
        let with_empty_segments = json!({
            "content": "Final answer.",
            "thinking": "T2",
            "segments": [],
            "toolRounds": [{
                "toolCallId": "  call-1  ",
                "toolName": "read_file",
                "toolArgs": "{\"path\":\"a.rs\"}",
                "toolContent": "file body",
                "status": "done",
                "llmRound": 1,
                "thinking": "T1",
                "assistantContent": "Let me check.",
            }],
        })
        .as_object()
        .unwrap()
        .clone();

        // Full chronological assembly from rounds runs on the unattested/seal
        // path; a patch base with empty `segments` stays un-renumbered.
        let mut stable = with_empty_segments.clone();
        normalize_unattested_projection_fields(&with_empty_segments, "assistant", "running")
            .apply_to(&mut stable);
        let segments = stable["segments"].as_array().unwrap();
        let summary: Vec<(&str, &str)> = segments
            .iter()
            .map(|seg| {
                (
                    seg["type"].as_str().unwrap(),
                    seg["blockId"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("thinking", "thinking:llm-1"),
                ("text", "text:llm-1"),
                ("tool_use", "tool:call-1"),
                ("thinking", "thinking:terminal"),
                ("text", "text:terminal"),
            ],
            "completed tool round and pre-tool narration must precede Round 2 terminal thinking/text: {segments:?}"
        );
        assert_eq!(segments[0]["text"], "T1");
        assert_eq!(segments[1]["text"], "Let me check.");
        assert_eq!(segments[2]["id"], "call-1");
        assert_eq!(segments[3]["text"], "T2");
        assert_eq!(segments[4]["text"], "Final answer.");
        assert_eq!(
            stabilize_for_patch(&stable, "assistant", "running").unwrap(),
            stable,
            "stabilization must be idempotent"
        );

        // Unattested full replacement without `segments` produces identical
        // chronological order for both running and completed turns.
        let mut without_segments = with_empty_segments.clone();
        without_segments.remove("segments");
        for status in ["running", "completed"] {
            let mut assembled = without_segments.clone();
            normalize_unattested_projection_fields(&assembled, "assistant", status)
                .apply_to(&mut assembled);
            assert_eq!(
                assembled["segments"], stable["segments"],
                "unattested {status} assembly must match running empty-segments assembly"
            );
        }
    }

    #[test]
    fn live_running_tool_without_stamped_prose_keeps_narration_before_tool() {
        let projection = json!({
            "content": "Checking files...",
            "thinking": "T1",
            "segments": [],
            "toolRounds": [{
                "toolCallId": "call-live",
                "toolName": "read_file",
                "toolArgs": "{}",
                "status": "running",
                "llmRound": 1,
            }],
        })
        .as_object()
        .unwrap()
        .clone();

        let mut stable = projection.clone();
        normalize_unattested_projection_fields(&projection, "assistant", "running")
            .apply_to(&mut stable);
        let segments = stable["segments"].as_array().unwrap();
        let summary: Vec<(&str, &str)> = segments
            .iter()
            .map(|seg| {
                (
                    seg["type"].as_str().unwrap(),
                    seg["blockId"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("thinking", "thinking:terminal"),
                ("text", "text:terminal"),
                ("tool_use", "tool:call-live"),
            ],
            "un-narrated live running tool must keep narration prefix before tool_use: {segments:?}"
        );
    }

    #[test]
    fn visible_tool_segment_preserves_provider_attempt_discarded() {
        let explicit = json!({
            "toolCallId": "call-discarded",
            "toolName": "read_file",
            "toolArgs": "{}",
            "status": "aborted",
            "_providerAttemptDiscarded": true,
        })
        .as_object()
        .unwrap()
        .clone();
        let seg = crate::turn::visible_tool_segment(&explicit, 0);
        assert_eq!(seg["_providerAttemptDiscarded"], json!(true));

        let superseded_badge = json!({
            "toolCallId": "call-superseded",
            "toolName": "web_search",
            "toolArgs": "{}",
            "results": [{"badge": "superseded"}],
        })
        .as_object()
        .unwrap()
        .clone();
        let seg = crate::turn::visible_tool_segment(&superseded_badge, 1);
        assert_eq!(seg["_providerAttemptDiscarded"], json!(true));

        let superseded_with_content = json!({
            "toolCallId": "call-kept",
            "toolName": "web_search",
            "toolArgs": "{}",
            "toolContent": "real output",
            "results": [{"badge": "superseded"}],
        })
        .as_object()
        .unwrap()
        .clone();
        let seg = crate::turn::visible_tool_segment(&superseded_with_content, 2);
        assert!(seg.get("_providerAttemptDiscarded").is_none());
    }
}
