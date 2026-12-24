//! Canonical Turn segment identity, execution-batching, and round-segment
//! assembly shared across `tofu-db`, `tofu-sql-authority`, and `tofu-tasks`.
//!
//! Pure `serde_json` invariants with zero storage I/O and zero panics so both
//! storage authorities and task orchestration stay bit-for-bit aligned.

use serde_json::{Map, Value};
use std::collections::HashMap;

pub const SEGMENT_TYPES: [&str; 4] = ["text", "thinking", "tool_use", "system_note"];
pub const RESUMABLE_TURN_STATUSES: [&str; 2] = ["interrupted", "truncated"];
pub const LIVE_ROUND_STATUSES: [&str; 7] = [
    "queued",
    "running",
    "searching",
    "executing",
    "pending_approval",
    "awaiting_human",
    "awaiting_stdin",
];
pub const SYNTHETIC_INBOX_MARKERS: [&str; 5] = [
    "_inboxInject",
    "_peerInject",
    "_userSteerInject",
    "_stallNudge",
    "_programSynthetic",
];
pub const CONTINUATION_BLOCK_PREFIXES: [&str; 2] = ["thinking:continuation-", "text:continuation-"];
pub const SUPERSEDED_PROVIDER_ATTEMPT_FIELD: &str = "_providerAttemptDiscarded";
pub const MAX_EXECUTION_ID_CHARS: usize = 256;
pub const MAX_LLM_ROUND_TEXT_CHARS: usize = 64;

/// Derived translation-cache fields cleared whenever an attended human input
/// edit modifies `projection.content`.
pub const ATTENDED_INPUT_TRANSLATION_KEYS: [&str; 14] = [
    "originalContent",
    "translatedContent",
    "translation",
    "_translateDone",
    "_translateSkippedReason",
    "_translateModel",
    "_translateFailed",
    "_translateError",
    "_translateTaskId",
    "_translateStatus",
    "_translateStatusKind",
    "_translatePartial",
    "_translatePartialByRound",
    "_showingTranslation",
];

/// Python `str.strip()` whitespace trim (Unicode `White_Space` plus ASCII
/// information separators U+001C..=U+001F).
pub fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// Python truthiness for JSON values (`false`/`null`/`0`/`""`/`[]`/`{}` are falsy).
pub fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(v)) => v.as_f64() != Some(0.0),
        Some(Value::String(v)) => !v.is_empty(),
        Some(Value::Array(v)) => !v.is_empty(),
        Some(Value::Object(v)) => !v.is_empty(),
    }
}

/// `isinstance(value, int) and not isinstance(value, bool)`.
pub fn strict_int(value: Option<&Value>) -> Option<i128> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from)),
        _ => None,
    }
}

/// Render a JSON scalar matching Python `str(value)`.
pub fn scalar_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// True when a tool-round object carries any synthetic context-injection marker.
pub fn is_synthetic_inbox_round(round: &Map<String, Value>) -> bool {
    SYNTHETIC_INBOX_MARKERS
        .iter()
        .any(|marker| json_truthy(round.get(*marker)))
}

/// True when a persisted tool round belongs to a superseded provider attempt
/// that never produced real tool output.
pub fn is_superseded_provider_attempt_round(round: &Map<String, Value>) -> bool {
    if round.get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD) == Some(&Value::Bool(true)) {
        return true;
    }
    let Some(Value::Array(results)) = round.get("results") else {
        return false;
    };
    let Some(Value::Object(first)) = results.first() else {
        return false;
    };
    if first.get("badge").and_then(Value::as_str) != Some("superseded") {
        return false;
    }
    let has_fetched_chars = first
        .get("fetchedChars")
        .and_then(Value::as_f64)
        .is_some_and(|chars| chars > 0.0);
    let has_real_result = round
        .get("toolContent")
        .is_some_and(|value| !value.is_null())
        || first.get("fetched") == Some(&Value::Bool(true))
        || has_fetched_chars;
    !has_real_result
}

/// Normalize an `attemptId`/`taskId` execution identifier value.
pub fn identity_text(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::String(text)) => text.as_str(),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            let formatted = number.to_string();
            return formatted.chars().take(MAX_EXECUTION_ID_CHARS).collect();
        }
        _ => return String::new(),
    };
    let trimmed: String = py_strip(raw).chars().take(MAX_EXECUTION_ID_CHARS).collect();
    if trimmed.starts_with("@dispatching:") {
        String::new()
    } else {
        trimmed
    }
}

/// Extract normalized `(attempt_id, task_id)` from a round/segment object.
pub fn execution_identity(value: &Map<String, Value>) -> (String, String) {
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

/// Extract a valid `llmRound` scalar (integer or bounded non-empty string).
pub fn execution_llm_round(value: &Map<String, Value>) -> Option<Value> {
    match value.get("llmRound") {
        Some(raw @ Value::Number(_)) if strict_int(Some(raw)).is_some() => Some(raw.clone()),
        Some(Value::String(raw)) => {
            let normalized = py_strip(raw);
            (!normalized.is_empty() && normalized.chars().count() <= MAX_LLM_ROUND_TEXT_CHARS)
                .then(|| Value::String(normalized.to_owned()))
        }
        _ => None,
    }
}

/// Build the block-ID suffix for a model execution batch.
pub fn model_batch_block_suffix(llm_round: &Value, attempt_id: &str, task_id: &str) -> String {
    let attempt = identity_text(Some(&Value::String(attempt_id.to_owned())));
    let scope = if attempt.is_empty() {
        identity_text(Some(&Value::String(task_id.to_owned())))
    } else {
        attempt
    };
    let prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("attempt-{scope}:")
    };
    format!("{prefix}llm-{}", scalar_str(llm_round))
}

/// Build the stable block-ID suffix for a tool round at `position`.
pub fn round_block_suffix(round: &Map<String, Value>, position: usize) -> String {
    let (attempt_id, task_id) = execution_identity(round);
    if let Some(llm_round) = execution_llm_round(round) {
        return model_batch_block_suffix(&llm_round, &attempt_id, &task_id);
    }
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
    match round.get("roundNum") {
        None | Some(Value::Null) => format!("{prefix}legacy-{position}"),
        Some(number) => format!("{prefix}round-{}", scalar_str(number)),
    }
}

/// Base execution-batch identity (`("llm", scope, llm_round)` or `("position", scope, position)`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BaseKey {
    pub llm: bool,
    pub scope: String,
    pub ident: String,
}

/// `(base_key, occurrence_index)`.
pub type BatchKey = (BaseKey, usize);

pub fn execution_batch_key(value: &Map<String, Value>, position: usize) -> BaseKey {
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
            ident: format!("i{}", scalar_str(&number)),
        },
        None => BaseKey {
            llm: false,
            scope,
            ident: position.to_string(),
        },
    }
}

pub fn round_number(value: &Map<String, Value>) -> Option<i128> {
    let mut raw = value.get("roundNum");
    if raw.is_none_or(Value::is_null) {
        if let Some(Value::Object(round)) = value.get("_round") {
            raw = round.get("roundNum");
        }
    }
    strict_int(raw)
}

pub fn is_tool_carrier(value: &Map<String, Value>) -> bool {
    value.get("type").and_then(Value::as_str) == Some("tool_use")
        || json_truthy(value.get("toolCallId"))
}

/// Partition visible rounds into ordered `(position, round, BatchKey)` entries.
///
/// Only visible rounds advance a batch while original archive positions are
/// preserved for legacy block IDs. `is_prose_type` lets callers enforce strict
/// unhashable-type validation when matching legacy SQL authority semantics.
pub fn try_execution_batch_keys<E, F>(
    values: &[Value],
    mut is_prose_type: F,
) -> Result<Vec<(usize, &Map<String, Value>, BatchKey)>, E>
where
    F: FnMut(Option<&Value>) -> Result<bool, E>,
{
    let mut occurrence_counts: HashMap<BaseKey, usize> = HashMap::new();
    let mut keys = Vec::with_capacity(values.len());
    let mut previous_base: Option<BaseKey> = None;
    let mut previous_value: Option<&Map<String, Value>> = None;
    let mut current_key: Option<BatchKey> = None;
    let mut current_has_tool = false;

    for (position, raw_value) in values.iter().enumerate() {
        let Some(value) = raw_value.as_object() else {
            continue;
        };
        if is_synthetic_inbox_round(value) {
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
                    && is_prose_type(value.get("type"))?
                    && !json_truthy(value.get("terminal"));
                let round_prose_after_tools = current_has_tool
                    && (json_truthy(value.get("assistantContent"))
                        || json_truthy(value.get("thinking")));
                starts_new_occurrence =
                    counter_restarted || prose_after_tools || round_prose_after_tools;
            }
        }
        let active_key = match current_key {
            Some(key) if !starts_new_occurrence => key,
            _ => {
                let counter = occurrence_counts.entry(base.clone()).or_insert(0);
                let next_key = (base.clone(), *counter);
                *counter += 1;
                current_has_tool = false;
                next_key
            }
        };
        keys.push((position, value, active_key.clone()));
        current_key = Some(active_key);
        current_has_tool = current_has_tool || is_tool_carrier(value);
        previous_base = Some(base);
        previous_value = Some(value);
    }
    Ok(keys)
}

/// Infallible `execution_batch_keys` wrapper for callers that treat non-string
/// `type` fields as non-prose.
pub fn execution_batch_keys(values: &[Value]) -> Vec<(usize, &Map<String, Value>, BatchKey)> {
    match try_execution_batch_keys::<std::convert::Infallible, _>(values, |val| {
        Ok(matches!(
            val.and_then(Value::as_str),
            Some("text" | "thinking")
        ))
    }) {
        Ok(keys) => keys,
        Err(infallible) => match infallible {},
    }
}

pub fn identity_fields(segment: &mut Map<String, Value>, attempt_id: &str, task_id: &str) {
    if !attempt_id.is_empty() {
        segment.insert("attemptId".to_owned(), Value::String(attempt_id.to_owned()));
    }
    if !task_id.is_empty() {
        segment.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    }
}

pub fn prose_segment(
    kind: &str,
    text: &str,
    block_id: String,
    llm_round: &Option<Value>,
) -> Map<String, Value> {
    let mut segment = Map::new();
    segment.insert("type".to_owned(), Value::String(kind.to_owned()));
    segment.insert("text".to_owned(), Value::String(text.to_owned()));
    segment.insert("blockId".to_owned(), Value::String(block_id));
    segment.insert("deliverable".to_owned(), Value::Bool(false));
    segment.insert(
        "llmRound".to_owned(),
        llm_round.clone().unwrap_or(Value::Null),
    );
    segment
}

/// Emit pre-tool thinking and assistant narration stamped on the first round
/// of an execution batch before its `tool_use` block.
pub fn build_round_segments<F>(
    round: &Map<String, Value>,
    index: usize,
    occurrence: usize,
    new_batch: bool,
    build_tool_segment: F,
) -> (Vec<Map<String, Value>>, bool)
where
    F: FnOnce(&Map<String, Value>, usize) -> Map<String, Value>,
{
    let llm_round = execution_llm_round(round);
    let mut segments = Vec::new();
    let mut batch_emitted_prose = false;
    if new_batch {
        let mut block_suffix = round_block_suffix(round, index);
        if occurrence != 0 {
            block_suffix.push_str(&format!(":occurrence-{occurrence}"));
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
    segments.push(build_tool_segment(round, index));
    (segments, batch_emitted_prose)
}

/// Construct a terminal thinking/text block with deterministic key insertion
/// order (`text` before `blockId` when `text_first` is true, matching SQL
/// authority assembly; `blockId` before `text` otherwise).
pub fn terminal_segment(
    kind: &str,
    text: &str,
    deliverable: bool,
    text_first: bool,
) -> Map<String, Value> {
    let mut segment = Map::new();
    segment.insert("type".to_owned(), Value::String(kind.to_owned()));
    if text_first {
        segment.insert("text".to_owned(), Value::String(text.to_owned()));
        segment.insert(
            "blockId".to_owned(),
            Value::String(format!("{kind}:terminal")),
        );
    } else {
        segment.insert(
            "blockId".to_owned(),
            Value::String(format!("{kind}:terminal")),
        );
        segment.insert("text".to_owned(), Value::String(text.to_owned()));
    }
    segment.insert("deliverable".to_owned(), Value::Bool(deliverable));
    segment.insert("terminal".to_owned(), Value::Bool(true));
    segment
}

/// Assemble ordered round segments and place terminal thinking/content either
/// after settled tools or spliced before a trailing live tool batch that has
/// no stamped pre-tool prose of its own.
pub fn try_assemble_segments<E, FP, FL, FT>(
    content: &str,
    thinking: &str,
    rounds: &[Value],
    terminal_text_first: bool,
    is_prose_type: FP,
    mut is_live_status: FL,
    mut build_tool_segment: FT,
) -> Result<Vec<Map<String, Value>>, E>
where
    FP: FnMut(Option<&Value>) -> Result<bool, E>,
    FL: FnMut(Option<&Value>) -> Result<bool, E>,
    FT: FnMut(&Map<String, Value>, usize) -> Map<String, Value>,
{
    let mut segments: Vec<Map<String, Value>> = Vec::new();
    let mut previous_batch_key: Option<&BatchKey> = None;
    let ordered_batch_keys = try_execution_batch_keys(rounds, is_prose_type)?;
    let mut trailing_first_tool: Option<usize> = None;
    let mut trailing_batch_live = false;
    let mut trailing_batch_prose = false;

    for (index, round, batch_key) in &ordered_batch_keys {
        let new_batch = previous_batch_key != Some(batch_key);
        if new_batch {
            previous_batch_key = Some(batch_key);
        }
        let (round_segments, batch_emitted_prose) = build_round_segments(
            round,
            *index,
            batch_key.1,
            new_batch,
            &mut build_tool_segment,
        );
        segments.extend(round_segments);
        if new_batch {
            trailing_first_tool = Some(segments.len() - 1);
            trailing_batch_live = false;
            trailing_batch_prose = batch_emitted_prose;
        }
        if is_live_status(round.get("status"))? {
            trailing_batch_live = true;
        }
    }

    let mut terminal_segments = Vec::new();
    if !thinking.is_empty() {
        terminal_segments.push(terminal_segment(
            "thinking",
            thinking,
            false,
            terminal_text_first,
        ));
    }
    if !content.is_empty() {
        terminal_segments.push(terminal_segment("text", content, true, terminal_text_first));
    }
    match trailing_first_tool {
        Some(insert_at)
            if !terminal_segments.is_empty() && trailing_batch_live && !trailing_batch_prose =>
        {
            segments.splice(insert_at..insert_at, terminal_segments);
        }
        _ => segments.extend(terminal_segments),
    }
    Ok(segments)
}

/// Infallible `assemble_segments` wrapper for callers using standard string
/// status checks.
pub fn assemble_segments<FT>(
    content: &str,
    thinking: &str,
    rounds: &[Value],
    terminal_text_first: bool,
    build_tool_segment: FT,
) -> Vec<Map<String, Value>>
where
    FT: FnMut(&Map<String, Value>, usize) -> Map<String, Value>,
{
    match try_assemble_segments::<std::convert::Infallible, _, _, _>(
        content,
        thinking,
        rounds,
        terminal_text_first,
        |val| {
            Ok(matches!(
                val.and_then(Value::as_str),
                Some("text" | "thinking")
            ))
        },
        |val| {
            Ok(val
                .and_then(Value::as_str)
                .is_some_and(|status| LIVE_ROUND_STATUSES.contains(&status)))
        },
        build_tool_segment,
    ) {
        Ok(segments) => segments,
        Err(infallible) => match infallible {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn execution_batch_keys_skips_synthetic_and_splits_unscoped_restarts() {
        let rounds = vec![
            json!({"_inboxInject": true, "toolCallId": "syn"}),
            json!({"llmRound": 1, "roundNum": 1, "toolCallId": "c1", "assistantContent": "step 1"}),
            json!({"llmRound": 1, "roundNum": 2, "toolCallId": "c2"}),
            json!({"llmRound": 1, "roundNum": 1, "toolCallId": "c3"}),
        ];
        let keys = execution_batch_keys(&rounds);
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0].0, 1);
        assert_eq!(keys[0].2 .1, 0);
        assert_eq!(keys[1].0, 2);
        assert_eq!(keys[1].2 .1, 0);
        assert_eq!(keys[2].0, 3);
        assert_eq!(keys[2].2 .1, 1);
    }

    #[test]
    fn assemble_segments_splices_terminal_before_live_tool_without_prose() {
        let rounds = vec![json!({
            "llmRound": 1,
            "toolCallId": "call-live",
            "status": "running",
        })];
        let segs = assemble_segments("working...", "pondering", &rounds, false, |round, _| {
            let mut m = Map::new();
            m.insert("type".into(), json!("tool_use"));
            m.insert("id".into(), round["toolCallId"].clone());
            m
        });
        let types: Vec<&str> = segs.iter().filter_map(|s| s["type"].as_str()).collect();
        assert_eq!(types, vec!["thinking", "text", "tool_use"]);
        assert_eq!(segs[0]["blockId"], "thinking:terminal");
        assert_eq!(segs[1]["blockId"], "text:terminal");
    }

    #[test]
    fn superseded_provider_attempt_round_matches_storage_parity_contract() {
        let discarded = json!({"_providerAttemptDiscarded": true})
            .as_object()
            .cloned()
            .unwrap();
        assert!(is_superseded_provider_attempt_round(&discarded));

        let superseded_empty = json!({"results": [{"badge": "superseded"}]})
            .as_object()
            .cloned()
            .unwrap();
        assert!(is_superseded_provider_attempt_round(&superseded_empty));

        let superseded_with_content =
            json!({"toolContent": "ok", "results": [{"badge": "superseded"}]})
                .as_object()
                .cloned()
                .unwrap();
        assert!(!is_superseded_provider_attempt_round(
            &superseded_with_content
        ));
    }

    #[test]
    fn identity_text_drops_dispatching_sentinel_and_strips_py_separators() {
        assert_eq!(identity_text(Some(&json!("\u{1f} att-1 \u{1e}"))), "att-1");
        assert_eq!(identity_text(Some(&json!("@dispatching:placeholder"))), "");
    }
}
