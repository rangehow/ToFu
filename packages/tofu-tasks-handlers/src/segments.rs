//! Pure-Rust segment assembly, derivation, serialization/rehydration, and editing
//! (`lib/tasks_pkg/segments/`).

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};

pub const SEG_THINKING: &str = "thinking";
pub const SEG_TEXT: &str = "text";
pub const SEG_TOOL_USE: &str = "tool_use";
pub const SEG_TOOL_RESULT: &str = "tool_result";
pub const SEG_SYSTEM_NOTE: &str = "system_note";

pub const SUPERSEDED_PROVIDER_ATTEMPT_FIELD: &str = "_providerAttemptDiscarded";

pub const SYNTHETIC_INBOX_MARKERS: &[&str] = &[
    "_inboxInject",
    "_peerInject",
    "_userSteerInject",
    "_stallNudge",
    "_programSynthetic",
];

pub const RESUMABLE_FINISH_REASONS: &[&str] = &[
    "interrupted",
    "server_offline",
    "premature_close",
    "length",
    "aborted",
];

pub const LIVE_ROUND_STATUSES: &[&str] = &[
    "queued",
    "searching",
    "executing",
    "pending_approval",
    "awaiting_human",
    "awaiting_stdin",
];

const MAX_EXECUTION_ID_CHARS: usize = 256;
const MAX_LLM_ROUND_TEXT_CHARS: usize = 64;
const MAX_SAFE_INT: i64 = 9_007_199_254_740_991;

/// Python truthiness helper on JSON values.
pub fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn is_synthetic_inbox_round(round: &Value) -> bool {
    let Some(obj) = round.as_object() else {
        return false;
    };
    SYNTHETIC_INBOX_MARKERS
        .iter()
        .any(|k| is_truthy(obj.get(*k)))
}

fn identity_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(_)) => String::new(),
        Some(Value::String(s)) => {
            let trimmed: String = s.trim().chars().take(MAX_EXECUTION_ID_CHARS).collect();
            if trimmed.starts_with("@dispatching:") {
                String::new()
            } else {
                trimmed
            }
        }
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LlmRoundId {
    Int(i64),
    Str(String),
}

impl LlmRoundId {
    pub fn to_value(&self) -> Value {
        match self {
            LlmRoundId::Int(i) => json!(i),
            LlmRoundId::Str(s) => Value::String(s.clone()),
        }
    }

    pub fn display_str(&self) -> String {
        match self {
            LlmRoundId::Int(i) => i.to_string(),
            LlmRoundId::Str(s) => s.clone(),
        }
    }
}

pub fn execution_llm_round(value: &Value) -> Option<LlmRoundId> {
    let obj = value.as_object()?;
    match obj.get("llmRound") {
        Some(Value::Number(n)) => n.as_i64().map(LlmRoundId::Int),
        Some(Value::String(s)) => {
            let normalized = s.trim();
            if !normalized.is_empty() && normalized.chars().count() <= MAX_LLM_ROUND_TEXT_CHARS {
                Some(LlmRoundId::Str(normalized.to_string()))
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn execution_identity(value: &Value) -> (String, String) {
    let Some(obj) = value.as_object() else {
        return (String::new(), String::new());
    };
    let attempt_raw = if is_truthy(obj.get("attemptId")) {
        obj.get("attemptId")
    } else {
        obj.get("_attemptId")
    };
    let task_raw = if is_truthy(obj.get("taskId")) {
        obj.get("taskId")
    } else {
        obj.get("_taskId")
    };
    (identity_text(attempt_raw), identity_text(task_raw))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BaseBatchKey {
    Llm(String, LlmRoundId),
    Position(String, usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BatchKey {
    pub base: BaseBatchKey,
    pub occurrence: usize,
}

fn round_number(value: &Value) -> Option<i64> {
    let obj = value.as_object()?;
    let raw = match obj.get("roundNum") {
        Some(v) if !v.is_null() => Some(v),
        _ => obj
            .get("_round")
            .and_then(Value::as_object)
            .and_then(|r| r.get("roundNum")),
    };
    match raw {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    }
}

fn is_tool_carrier(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("type").and_then(Value::as_str) == Some(SEG_TOOL_USE)
        || is_truthy(obj.get("toolCallId"))
}

pub fn execution_batch_keys(values: &[Value]) -> Vec<BatchKey> {
    let mut occurrence_counts: HashMap<BaseBatchKey, usize> = HashMap::new();
    let mut keys: Vec<BatchKey> = Vec::with_capacity(values.len());
    let mut previous_base: Option<BaseBatchKey> = None;
    let mut previous_value: Option<&Value> = None;
    let mut current_key: Option<BatchKey> = None;
    let mut current_has_tool = false;
    let empty_obj = Value::Object(Map::new());

    for (position, raw_value) in values.iter().enumerate() {
        let value = if raw_value.is_object() {
            raw_value
        } else {
            &empty_obj
        };
        let (attempt_id, task_id) = execution_identity(value);
        let scope = if !attempt_id.is_empty() {
            attempt_id.clone()
        } else {
            task_id.clone()
        };
        let base = match execution_llm_round(value) {
            Some(lr) => BaseBatchKey::Llm(scope, lr),
            None => BaseBatchKey::Position(scope, position),
        };
        let unscoped = attempt_id.is_empty() && task_id.is_empty();
        let mut starts_new_occurrence =
            current_key.is_none() || previous_base.as_ref() != Some(&base);

        if !starts_new_occurrence && unscoped {
            if let Some(prev_val) = previous_value {
                let prev_round = round_number(prev_val);
                let cur_round = round_number(value);
                let counter_restarted = match (prev_round, cur_round) {
                    (Some(p), Some(c)) => c <= p,
                    _ => false,
                };
                let obj = value.as_object();
                let seg_type = obj.and_then(|o| o.get("type")).and_then(Value::as_str);
                let prose_after_tools = current_has_tool
                    && matches!(seg_type, Some(SEG_TEXT) | Some(SEG_THINKING))
                    && !is_truthy(obj.and_then(|o| o.get("terminal")));
                let round_prose_after_tools = current_has_tool
                    && (is_truthy(obj.and_then(|o| o.get("assistantContent")))
                        || is_truthy(obj.and_then(|o| o.get("thinking"))));
                starts_new_occurrence =
                    counter_restarted || prose_after_tools || round_prose_after_tools;
            }
        }

        if starts_new_occurrence {
            let occ = *occurrence_counts.get(&base).unwrap_or(&0);
            occurrence_counts.insert(base.clone(), occ + 1);
            current_key = Some(BatchKey {
                base: base.clone(),
                occurrence: occ,
            });
            current_has_tool = false;
        }

        keys.push(current_key.clone().expect("initialized"));
        current_has_tool = current_has_tool || is_tool_carrier(value);
        previous_base = Some(base);
        previous_value = Some(value);
    }

    keys
}

pub fn model_batch_block_suffix(llm_round: &LlmRoundId, attempt_id: &str, task_id: &str) -> String {
    let scope = if !attempt_id.is_empty() {
        attempt_id
    } else {
        task_id
    };
    if scope.is_empty() {
        format!("llm-{}", llm_round.display_str())
    } else {
        format!("attempt-{scope}:llm-{}", llm_round.display_str())
    }
}

pub fn round_block_suffix(round_dict: &Value, position: usize) -> String {
    let (attempt_id, task_id) = execution_identity(round_dict);
    let scope = if !attempt_id.is_empty() {
        attempt_id.as_str()
    } else {
        task_id.as_str()
    };
    if let Some(lr) = execution_llm_round(round_dict) {
        return model_batch_block_suffix(&lr, &attempt_id, &task_id);
    }
    let scope_prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("attempt-{scope}:")
    };
    if let Some(rn) = round_dict.get("roundNum").filter(|v| !v.is_null()) {
        let rn_str = match rn {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
            _ => rn.to_string(),
        };
        return format!("{scope_prefix}round-{rn_str}");
    }
    format!("{scope_prefix}legacy-{position}")
}

pub fn tool_block_id(round_dict: &Value, position: usize) -> String {
    let tc_id = match round_dict.get("toolCallId") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        _ => String::new(),
    };
    if !tc_id.is_empty() {
        format!("tool:{tc_id}")
    } else {
        format!("tool:{}", round_block_suffix(round_dict, position))
    }
}

pub fn is_superseded_provider_attempt_round(round_dict: &Value) -> bool {
    let Some(obj) = round_dict.as_object() else {
        return false;
    };
    if obj
        .get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD)
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if status != "superseded" {
        return false;
    }
    if obj.get("toolContent").is_some_and(Value::is_string) {
        return false;
    }
    let results = obj.get("results");
    if let Some(arr) = results.and_then(Value::as_array) {
        if !arr.is_empty() {
            return false;
        }
    }
    true
}

/// Build one `tool_use` segment from a round dict (without embedding `_round`
/// unless `include_round` is true).
pub fn tool_use_segment_from_round(
    round_dict: &Value,
    position: usize,
    include_round: bool,
) -> Value {
    let mut result = Map::new();
    result.insert(
        "content".to_string(),
        round_dict
            .get("toolContent")
            .cloned()
            .unwrap_or(Value::Null),
    );
    if let Some(status) = round_dict.get("status").and_then(Value::as_str) {
        if !status.is_empty() {
            result.insert("status".to_string(), Value::String(status.to_string()));
        }
    }
    if let Some(mc) = round_dict.get("toolModelContent") {
        if !mc.is_null() {
            result.insert("modelContent".to_string(), mc.clone());
        }
    }

    let mut seg = Map::new();
    seg.insert("type".to_string(), Value::String(SEG_TOOL_USE.to_string()));
    seg.insert(
        "blockId".to_string(),
        Value::String(tool_block_id(round_dict, position)),
    );
    seg.insert(
        "id".to_string(),
        round_dict
            .get("toolCallId")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    seg.insert(
        "name".to_string(),
        round_dict
            .get("toolName")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    seg.insert(
        "input".to_string(),
        round_dict
            .get("toolArgs")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    seg.insert(
        "llmRound".to_string(),
        execution_llm_round(round_dict)
            .map(|r| r.to_value())
            .unwrap_or(Value::Null),
    );
    seg.insert("result".to_string(), Value::Object(result));
    if include_round {
        seg.insert("_round".to_string(), round_dict.clone());
    }
    if let Some(Value::Number(n)) = round_dict.get("roundNum") {
        if let Some(rn) = n.as_i64() {
            if (0..=MAX_SAFE_INT).contains(&rn) {
                seg.insert("roundNum".to_string(), json!(rn));
            }
        }
    }
    let (attempt_id, task_id) = execution_identity(round_dict);
    if !attempt_id.is_empty() {
        seg.insert("attemptId".to_string(), Value::String(attempt_id));
    }
    if !task_id.is_empty() {
        seg.insert("taskId".to_string(), Value::String(task_id));
    }
    if is_superseded_provider_attempt_round(round_dict) {
        seg.insert(
            SUPERSEDED_PROVIDER_ATTEMPT_FIELD.to_string(),
            Value::Bool(true),
        );
    }
    Value::Object(seg)
}

// ── _serde ───────────────────────────────────────────────────────────────

pub fn segments_to_json(segments: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(segments.len());
    for s in segments {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some(SEG_TOOL_USE)
            && obj.contains_key("_round")
        {
            let mut copy = Map::with_capacity(obj.len().saturating_sub(1));
            for (k, v) in obj {
                if k != "_round" {
                    copy.insert(k.clone(), v.clone());
                }
            }
            out.push(Value::Object(copy));
        } else {
            out.push(s.clone());
        }
    }
    out
}

fn text_identity(v: Option<&Value>) -> &str {
    v.and_then(Value::as_str).unwrap_or("")
}

pub fn segment_round_compatible(segment: &Value, round_entry: &Value) -> bool {
    let Some(so) = segment.as_object() else {
        return false;
    };
    let Some(ro) = round_entry.as_object() else {
        return false;
    };
    let seg_id = text_identity(so.get("id"));
    let rnd_id = text_identity(ro.get("toolCallId"));
    if !seg_id.is_empty() && !rnd_id.is_empty() && seg_id != rnd_id {
        return false;
    }
    let seg_name = text_identity(so.get("name"));
    let rnd_name = text_identity(ro.get("toolName"));
    if !seg_name.is_empty() && !rnd_name.is_empty() && seg_name != rnd_name {
        return false;
    }
    let (seg_attempt, seg_task) = execution_identity(segment);
    let (rnd_attempt, rnd_task) = execution_identity(round_entry);
    if (!seg_attempt.is_empty() && !rnd_attempt.is_empty() && seg_attempt != rnd_attempt)
        || (!seg_task.is_empty() && !rnd_task.is_empty() && seg_task != rnd_task)
    {
        return false;
    }
    let seg_lr = execution_llm_round(segment);
    let rnd_lr = execution_llm_round(round_entry);
    if let (Some(a), Some(b)) = (&seg_lr, &rnd_lr) {
        if a != b {
            return false;
        }
    }
    !seg_id.is_empty() || !rnd_id.is_empty() || !seg_name.is_empty() || !rnd_name.is_empty()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CarrierIdentityKey {
    scope: String,
    llm_round: Option<LlmRoundId>,
    call_id: String,
    name: String,
}

fn carrier_identity_key(value: &Value, is_segment: bool) -> Option<CarrierIdentityKey> {
    let obj = value.as_object()?;
    let call_id = text_identity(obj.get(if is_segment { "id" } else { "toolCallId" }));
    let name = text_identity(obj.get(if is_segment { "name" } else { "toolName" }));
    if call_id.is_empty() && name.is_empty() {
        return None;
    }
    let (attempt_id, task_id) = execution_identity(value);
    let scope = if !attempt_id.is_empty() {
        attempt_id
    } else {
        task_id
    };
    Some(CarrierIdentityKey {
        scope,
        llm_round: execution_llm_round(value),
        call_id: call_id.to_string(),
        name: name.to_string(),
    })
}

/// Returns `(rehydrated_segments, unmatched_tool_uses)`.
pub fn rehydrate_segments(thin_segments: &[Value], tool_rounds: &[Value]) -> (Vec<Value>, usize) {
    let mut candidates: HashMap<CarrierIdentityKey, VecDeque<&Value>> = HashMap::new();
    for round_entry in tool_rounds {
        if !round_entry.is_object() || is_synthetic_inbox_round(round_entry) {
            continue;
        }
        if let Some(key) = carrier_identity_key(round_entry, false) {
            candidates.entry(key).or_default().push_back(round_entry);
        }
    }

    let mut out = Vec::with_capacity(thin_segments.len());
    let mut unmatched = 0usize;
    for source_seg in thin_segments {
        let Some(obj) = source_seg.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some(SEG_TOOL_USE) {
            let matched = carrier_identity_key(source_seg, true).and_then(|key| {
                let queue = candidates.get_mut(&key)?;
                let front = queue.front()?;
                if segment_round_compatible(source_seg, front) {
                    queue.pop_front()
                } else {
                    None
                }
            });
            if let Some(round_entry) = matched {
                let mut merged = obj.clone();
                merged.insert("_round".to_string(), round_entry.clone());
                out.push(Value::Object(merged));
            } else {
                unmatched += 1;
                if obj.contains_key("_round") {
                    let mut cleaned = Map::with_capacity(obj.len().saturating_sub(1));
                    for (k, v) in obj {
                        if k != "_round" {
                            cleaned.insert(k.clone(), v.clone());
                        }
                    }
                    out.push(Value::Object(cleaned));
                } else {
                    out.push(source_seg.clone());
                }
            }
        } else {
            out.push(source_seg.clone());
        }
    }
    (out, unmatched)
}

// ── _derive ──────────────────────────────────────────────────────────────

pub fn derive_content(segments: &[Value]) -> String {
    let mut out = String::new();
    for s in segments {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some(SEG_TEXT)
            && is_truthy(obj.get("deliverable"))
        {
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
    }
    out
}

pub fn derive_thinking(segments: &[Value]) -> String {
    for s in segments {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some(SEG_THINKING)
            && is_truthy(obj.get("terminal"))
        {
            return obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
    }
    String::new()
}

pub fn derive_tool_rounds(segments: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for s in segments {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some(SEG_TOOL_USE) {
            if let Some(round) = obj.get("_round") {
                out.push(round.clone());
            }
        }
    }
    out
}

pub fn rounds_view_from_segments(segments: &[Value]) -> Vec<Value> {
    let mut batch_text: HashMap<BatchKey, String> = HashMap::new();
    let mut batch_think: HashMap<BatchKey, String> = HashMap::new();
    let mut batch_sig: HashMap<BatchKey, String> = HashMap::new();
    let mut batch_model_text: HashMap<BatchKey, String> = HashMap::new();
    let ordered_batch_keys = execution_batch_keys(segments);

    for (position, s) in segments.iter().enumerate() {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if is_truthy(obj.get("terminal")) {
            continue;
        }
        let batch_key = &ordered_batch_keys[position];
        match obj.get("type").and_then(Value::as_str) {
            Some(SEG_TEXT) if !is_truthy(obj.get("deliverable")) => {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    batch_text
                        .entry(batch_key.clone())
                        .or_insert_with(|| text.to_string());
                    if let Some(mt) = obj.get("modelText").and_then(Value::as_str) {
                        batch_model_text
                            .entry(batch_key.clone())
                            .or_insert_with(|| mt.to_string());
                    }
                }
            }
            Some(SEG_THINKING) => {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    batch_think
                        .entry(batch_key.clone())
                        .or_insert_with(|| text.to_string());
                }
                if let Some(sig) = obj.get("signature").and_then(Value::as_str) {
                    if !sig.is_empty() {
                        batch_sig
                            .entry(batch_key.clone())
                            .or_insert_with(|| sig.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    let mut rounds = Vec::new();
    let mut seen_prose_batches: HashSet<BatchKey> = HashSet::new();
    for (position, s) in segments.iter().enumerate() {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some(SEG_TOOL_USE) {
            continue;
        }
        let batch_key = &ordered_batch_keys[position];
        let first_in_batch = seen_prose_batches.insert(batch_key.clone());
        let result = obj.get("result").and_then(Value::as_object);
        let origin = obj.get("_round").and_then(Value::as_object);
        let (attempt_id, task_id) = match origin {
            Some(_) => execution_identity(obj.get("_round").unwrap()),
            None => execution_identity(s),
        };
        let mut call_id = obj
            .get("id")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        if call_id.as_str() == Some("") {
            if let Some(orig) = origin {
                if matches!(orig.get("toolCallId"), None | Some(Value::Null)) {
                    call_id = Value::Null;
                }
            }
        }
        let mut replay = origin.cloned().unwrap_or_default();
        replay.insert("attemptId".to_string(), Value::String(attempt_id));
        replay.insert("taskId".to_string(), Value::String(task_id));
        replay.insert(
            "llmRound".to_string(),
            execution_llm_round(s)
                .map(|r| r.to_value())
                .unwrap_or(Value::Null),
        );
        replay.insert("toolCallId".to_string(), call_id);
        replay.insert(
            "toolName".to_string(),
            obj.get("name")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        replay.insert(
            "toolArgs".to_string(),
            obj.get("input")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        replay.insert(
            "toolContent".to_string(),
            result
                .and_then(|r| r.get("content"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        replay.insert(
            "status".to_string(),
            result
                .and_then(|r| r.get("status"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        match result.and_then(|r| r.get("modelContent")) {
            None | Some(Value::Null) => {
                replay.remove("toolModelContent");
            }
            Some(mc) => {
                replay.insert("toolModelContent".to_string(), mc.clone());
            }
        }
        for (field, map) in [
            ("assistantModelContent", &batch_model_text),
            ("assistantContent", &batch_text),
            ("thinking", &batch_think),
            ("thinkingSignature", &batch_sig),
        ] {
            let val = if first_in_batch {
                map.get(batch_key).filter(|v| !v.is_empty())
            } else {
                None
            };
            if let Some(v) = val {
                replay.insert(field.to_string(), Value::String(v.clone()));
            } else {
                replay.remove(field);
            }
        }
        if obj
            .get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD)
            .and_then(Value::as_bool)
            == Some(true)
        {
            replay.insert(
                SUPERSEDED_PROVIDER_ATTEMPT_FIELD.to_string(),
                Value::Bool(true),
            );
        }
        rounds.push(Value::Object(replay));
    }
    rounds
}

// ── _edit ────────────────────────────────────────────────────────────────

pub fn apply_edited_deliverable(segments: &[Value], new_content: &str) -> Option<Vec<Value>> {
    if segments.is_empty() {
        return None;
    }
    let mut out: Vec<Value> = segments.iter().filter(|s| s.is_object()).cloned().collect();
    if out.is_empty() {
        return None;
    }
    for s in &mut out {
        if let Some(obj) = s.as_object_mut() {
            if obj.get("type").and_then(Value::as_str) == Some(SEG_TEXT)
                && is_truthy(obj.get("terminal"))
                && is_truthy(obj.get("deliverable"))
            {
                let cur = obj.get("text").and_then(Value::as_str).unwrap_or("");
                if cur == new_content {
                    return None;
                }
                obj.insert("text".to_string(), Value::String(new_content.to_string()));
                return Some(out);
            }
        }
    }
    if new_content.is_empty() {
        return None;
    }
    out.push(json!({
        "type": SEG_TEXT,
        "text": new_content,
        "deliverable": true,
        "terminal": true,
    }));
    Some(out)
}

// ── _assemble: continuation prose + injected notes + full assembly ───────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AnchorThreshold {
    Never,
    Round(i64),
    Always,
}

fn note_anchor_threshold(segment: &Value) -> AnchorThreshold {
    let Some(obj) = segment.as_object() else {
        return AnchorThreshold::Never;
    };
    if is_truthy(obj.get("terminal")) {
        return AnchorThreshold::Always;
    }
    let seg_round = match obj.get("llmRound") {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => return AnchorThreshold::Never,
        },
        _ => return AnchorThreshold::Never,
    };
    let is_sys_note = obj.get("type").and_then(Value::as_str) == Some(SEG_SYSTEM_NOTE);
    let block_id = obj.get("blockId").and_then(Value::as_str).unwrap_or("");
    let is_continuation = block_id.starts_with("thinking:continuation-")
        || block_id.starts_with("text:continuation-");
    if is_sys_note || is_continuation {
        AnchorThreshold::Round(seg_round)
    } else {
        AnchorThreshold::Round(seg_round.saturating_add(1))
    }
}

fn anchors_note(threshold: AnchorThreshold, lr: Option<i64>) -> bool {
    match lr {
        None => threshold == AnchorThreshold::Always,
        Some(r) => match threshold {
            AnchorThreshold::Always => true,
            AnchorThreshold::Never => false,
            AnchorThreshold::Round(t) => r < t,
        },
    }
}

fn outside_note_scope(
    attempt_id: Option<&Value>,
    task_id: Option<&Value>,
    note_attempt: Option<&Value>,
    note_task: Option<&Value>,
) -> bool {
    let attempt_diff =
        is_truthy(note_attempt) && is_truthy(attempt_id) && note_attempt != attempt_id;
    let task_diff = is_truthy(note_task) && is_truthy(task_id) && note_task != task_id;
    attempt_diff || task_diff
}

struct PlacedNote {
    gap: usize,
    segment: Value,
    threshold: AnchorThreshold,
}

struct NotePlacement {
    blocks: Vec<Value>,
    thresholds: Option<Vec<AnchorThreshold>>,
    scope_maxima: HashMap<(Option<String>, Option<String>), Vec<AnchorThreshold>>,
    notes: Vec<PlacedNote>,
    by_identity: HashMap<(String, String, String), usize>,
}

impl NotePlacement {
    fn new(segments: Vec<Value>) -> Self {
        let mut me = Self {
            blocks: Vec::new(),
            thresholds: None,
            scope_maxima: HashMap::new(),
            notes: Vec::new(),
            by_identity: HashMap::new(),
        };
        for seg in segments {
            if seg.get("type").and_then(Value::as_str) == Some(SEG_SYSTEM_NOTE) {
                let idx = me.notes.len();
                let gap = me.blocks.len();
                me.insert_note(idx, gap, seg);
            } else {
                me.blocks.push(seg);
            }
        }
        me
    }

    fn key(seg: &Value) -> Option<(String, String, String)> {
        let block_id = seg.get("blockId").and_then(Value::as_str)?;
        let (a, t) = execution_identity(seg);
        Some((block_id.to_string(), a, t))
    }

    fn insert_note(&mut self, index: usize, gap: usize, segment: Value) {
        let threshold = note_anchor_threshold(&segment);
        self.notes.insert(
            index,
            PlacedNote {
                gap,
                segment,
                threshold,
            },
        );
        // Re-index existing identity map entries shifted right by insertion.
        for val in self.by_identity.values_mut() {
            if *val >= index {
                *val += 1;
            }
        }
        if let Some(k) = Self::key(&self.notes[index].segment) {
            self.by_identity.entry(k).or_insert(index);
        }
    }

    fn first_anchoring_block(
        &mut self,
        lr: Option<i64>,
        note_attempt: Option<&Value>,
        note_task: Option<&Value>,
    ) -> usize {
        let scope_key = (
            note_attempt
                .filter(|v| is_truthy(Some(*v)))
                .map(|v| v.to_string()),
            note_task
                .filter(|v| is_truthy(Some(*v)))
                .map(|v| v.to_string()),
        );
        if !self.scope_maxima.contains_key(&scope_key) {
            if self.thresholds.is_none() {
                self.thresholds = Some(self.blocks.iter().map(note_anchor_threshold).collect());
            }
            let base = self.thresholds.as_ref().unwrap();
            let has_scope = is_truthy(note_attempt) || is_truthy(note_task);
            let mut running = Vec::with_capacity(base.len());
            let mut cur_max = AnchorThreshold::Never;
            for (block, &thr) in self.blocks.iter().zip(base.iter()) {
                let eff = if has_scope
                    && outside_note_scope(
                        block.get("attemptId"),
                        block.get("taskId"),
                        note_attempt,
                        note_task,
                    ) {
                    AnchorThreshold::Never
                } else {
                    thr
                };
                if eff > cur_max {
                    cur_max = eff;
                }
                running.push(cur_max);
            }
            self.scope_maxima.insert(scope_key.clone(), running);
        }
        let maxima = self.scope_maxima.get(&scope_key).unwrap();
        match lr {
            None => maxima.partition_point(|&m| m < AnchorThreshold::Always),
            Some(r) => maxima.partition_point(|&m| m <= AnchorThreshold::Round(r)),
        }
    }

    fn place(&mut self, note_segment: Value, lr: Option<i64>) {
        let existing_idx = if let Some(k) = Self::key(&note_segment) {
            self.by_identity.get(&k).copied()
        } else {
            let ident = execution_identity(&note_segment);
            let bid = note_segment.get("blockId");
            self.notes.iter().position(|n| {
                n.segment.get("blockId") == bid && execution_identity(&n.segment) == ident
            })
        };
        if let Some(idx) = existing_idx {
            self.notes[idx].threshold = note_anchor_threshold(&note_segment);
            self.notes[idx].segment = note_segment;
            return;
        }
        let note_attempt = note_segment.get("attemptId").cloned();
        let note_task = note_segment.get("taskId").cloned();
        let anchor = self.first_anchoring_block(lr, note_attempt.as_ref(), note_task.as_ref());
        for (index, note) in self.notes.iter().enumerate() {
            if note.gap > anchor {
                self.insert_note(index, anchor, note_segment);
                return;
            }
            if anchors_note(note.threshold, lr)
                && !outside_note_scope(
                    note.segment.get("attemptId"),
                    note.segment.get("taskId"),
                    note_attempt.as_ref(),
                    note_task.as_ref(),
                )
            {
                let gap = note.gap;
                self.insert_note(index, gap, note_segment);
                return;
            }
        }
        let len = self.notes.len();
        self.insert_note(len, anchor, note_segment);
    }

    fn merged(self) -> Vec<Value> {
        let mut merged = Vec::with_capacity(self.blocks.len() + self.notes.len());
        let mut start = 0usize;
        let blocks = self.blocks;
        for note in self.notes {
            merged.extend_from_slice(&blocks[start..note.gap]);
            merged.push(note.segment);
            start = note.gap;
        }
        merged.extend_from_slice(&blocks[start..]);
        merged
    }
}

pub fn insert_continuation_prose_segments(segments: &mut Vec<Value>, records: &[Value]) {
    for rec in records {
        let Some(ro) = rec.as_object() else {
            continue;
        };
        let position = ro.get("position").and_then(Value::as_u64).unwrap_or(0) as usize;
        let Some(entry) = ro.get("entry").and_then(Value::as_object) else {
            continue;
        };
        let held: HashSet<&str> = ro
            .get("held")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut text = entry.get("content").and_then(Value::as_str).unwrap_or("");
        let mut think = entry.get("thinking").and_then(Value::as_str).unwrap_or("");
        if held.contains("content") {
            text = "";
        }
        if held.contains("thinking") {
            think = "";
        }
        if text.trim().is_empty() && think.trim().is_empty() {
            continue;
        }
        let lr = entry.get("llmRound").and_then(Value::as_i64);
        let attempt_id = entry
            .get("attemptId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let task_id = entry
            .get("taskId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let mut index = segments.len();
        if let Some(lr_val) = lr {
            for (i, seg) in segments.iter().enumerate() {
                if let Some(sr) = seg.get("llmRound").and_then(Value::as_i64) {
                    if sr >= lr_val {
                        index = i;
                        break;
                    }
                }
            }
        }
        let block_suffix = format!("continuation-{position}");
        let mut inserted = Vec::new();
        if !think.is_empty() {
            let mut m = Map::new();
            m.insert("type".into(), Value::String(SEG_THINKING.into()));
            m.insert("text".into(), Value::String(think.into()));
            m.insert(
                "blockId".into(),
                Value::String(format!("thinking:{block_suffix}")),
            );
            m.insert("deliverable".into(), Value::Bool(false));
            m.insert(
                "llmRound".into(),
                lr.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            if let Some(a) = attempt_id {
                m.insert("attemptId".into(), Value::String(a.into()));
            }
            if let Some(t) = task_id {
                m.insert("taskId".into(), Value::String(t.into()));
            }
            inserted.push(Value::Object(m));
        }
        if !text.is_empty() {
            let mut m = Map::new();
            m.insert("type".into(), Value::String(SEG_TEXT.into()));
            m.insert("text".into(), Value::String(text.into()));
            m.insert(
                "blockId".into(),
                Value::String(format!("text:{block_suffix}")),
            );
            m.insert("deliverable".into(), Value::Bool(false));
            m.insert(
                "llmRound".into(),
                lr.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            if let Some(a) = attempt_id {
                m.insert("attemptId".into(), Value::String(a.into()));
            }
            if let Some(t) = task_id {
                m.insert("taskId".into(), Value::String(t.into()));
            }
            inserted.push(Value::Object(m));
        }
        for (offset, seg) in inserted.into_iter().enumerate() {
            segments.insert(index + offset, seg);
        }
    }
}

pub fn merge_injected_note_segments(
    segments: Vec<Value>,
    notes: &[Value],
    note_kinds: &HashSet<String>,
    note_actions: &HashSet<String>,
    reason_limit: usize,
) -> Vec<Value> {
    if notes.is_empty() {
        return segments;
    }
    let mut placement: Option<NotePlacement> = None;
    let mut segs_opt = Some(segments);
    for (position, entry) in notes.iter().enumerate() {
        let Some(eo) = entry.as_object() else {
            continue;
        };
        let Some(raw_kind) = eo.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let text = eo.get("text").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            continue;
        }
        let kind = if note_kinds.contains(raw_kind) {
            raw_kind
        } else {
            "system-intervention"
        };
        let lr = eo.get("llmRound").and_then(Value::as_i64);
        let action = eo
            .get("action")
            .and_then(Value::as_str)
            .filter(|a| note_actions.contains(*a))
            .unwrap_or("prompt");
        let block_id = eo
            .get("blockId")
            .filter(|v| is_truthy(Some(*v)))
            .cloned()
            .unwrap_or_else(|| Value::String(format!("system-note:{kind}-{position}")));

        let mut note_seg = Map::new();
        note_seg.insert("type".into(), Value::String(SEG_SYSTEM_NOTE.into()));
        note_seg.insert("blockId".into(), block_id);
        note_seg.insert("text".into(), Value::String(text.into()));
        note_seg.insert("noteKind".into(), Value::String(kind.into()));
        note_seg.insert("action".into(), Value::String(action.into()));
        if let Some(reason) = eo.get("reason").and_then(Value::as_str) {
            let truncated: String = reason.chars().take(reason_limit).collect();
            note_seg.insert("reason".into(), Value::String(truncated));
        }
        note_seg.insert(
            "llmRound".into(),
            lr.map(|v| json!(v)).unwrap_or(Value::Null),
        );
        if let Some(a) = eo.get("attemptId").and_then(Value::as_str) {
            if !a.is_empty() {
                note_seg.insert("attemptId".into(), Value::String(a.into()));
            }
        }
        if let Some(t) = eo.get("taskId").and_then(Value::as_str) {
            if !t.is_empty() {
                note_seg.insert("taskId".into(), Value::String(t.into()));
            }
        }

        if placement.is_none() {
            placement = Some(NotePlacement::new(segs_opt.take().unwrap()));
        }
        placement
            .as_mut()
            .unwrap()
            .place(Value::Object(note_seg), lr);
    }
    match placement {
        Some(p) => p.merged(),
        None => segs_opt.unwrap_or_default(),
    }
}

/// Build one round's segments (`[thinking?, text?, tool_use]`) plus `batch_emitted_prose`.
pub fn build_round_segments(
    round_dict: &Value,
    idx: usize,
    occurrence: usize,
    new_batch: bool,
    include_round: bool,
) -> (Vec<Value>, bool) {
    let lr_val = execution_llm_round(round_dict)
        .map(|r| r.to_value())
        .unwrap_or(Value::Null);
    let mut segments = Vec::new();
    let mut batch_emitted_prose = false;

    if new_batch {
        let mut block_suffix = round_block_suffix(round_dict, idx);
        if occurrence > 0 {
            block_suffix.push_str(&format!(":occurrence-{occurrence}"));
        }
        let (attempt_id, task_id) = execution_identity(round_dict);

        let think = round_dict
            .get("thinking")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !think.is_empty() {
            let mut m = Map::new();
            m.insert("type".into(), Value::String(SEG_THINKING.into()));
            m.insert("text".into(), Value::String(think.into()));
            m.insert(
                "blockId".into(),
                Value::String(format!("thinking:{block_suffix}")),
            );
            m.insert("deliverable".into(), Value::Bool(false));
            m.insert("llmRound".into(), lr_val.clone());
            if !attempt_id.is_empty() {
                m.insert("attemptId".into(), Value::String(attempt_id.clone()));
            }
            if !task_id.is_empty() {
                m.insert("taskId".into(), Value::String(task_id.clone()));
            }
            if let Some(sig) = round_dict.get("thinkingSignature").and_then(Value::as_str) {
                if !sig.is_empty() {
                    m.insert("signature".into(), Value::String(sig.into()));
                }
            }
            segments.push(Value::Object(m));
        }

        let ac = round_dict
            .get("assistantContent")
            .and_then(Value::as_str)
            .unwrap_or("");
        let model_ac = round_dict
            .get("assistantModelContent")
            .and_then(Value::as_str)
            .unwrap_or(ac);
        if !model_ac.is_empty() && ac.is_empty() {
            let mut m = Map::new();
            m.insert("type".into(), Value::String(SEG_TEXT.into()));
            m.insert("text".into(), Value::String(String::new()));
            m.insert(
                "blockId".into(),
                Value::String(format!("text:{block_suffix}")),
            );
            m.insert("deliverable".into(), Value::Bool(false));
            m.insert("llmRound".into(), lr_val.clone());
            m.insert("modelText".into(), Value::String(model_ac.into()));
            if !attempt_id.is_empty() {
                m.insert("attemptId".into(), Value::String(attempt_id.clone()));
            }
            if !task_id.is_empty() {
                m.insert("taskId".into(), Value::String(task_id.clone()));
            }
            segments.push(Value::Object(m));
        }
        if !ac.is_empty() {
            let mut m = Map::new();
            m.insert("type".into(), Value::String(SEG_TEXT.into()));
            m.insert("text".into(), Value::String(ac.into()));
            m.insert(
                "blockId".into(),
                Value::String(format!("text:{block_suffix}")),
            );
            m.insert("deliverable".into(), Value::Bool(false));
            m.insert("llmRound".into(), lr_val.clone());
            if !model_ac.is_empty() {
                m.insert("modelText".into(), Value::String(model_ac.into()));
            }
            if !attempt_id.is_empty() {
                m.insert("attemptId".into(), Value::String(attempt_id.clone()));
            }
            if !task_id.is_empty() {
                m.insert("taskId".into(), Value::String(task_id.clone()));
            }
            segments.push(Value::Object(m));
        }
        batch_emitted_prose = !think.is_empty() || !ac.is_empty();
    }

    segments.push(tool_use_segment_from_round(round_dict, idx, include_round));
    (segments, batch_emitted_prose)
}

/// Assemble full turn tail (continuation prose + injected notes + terminal blocks with live pre-tool placement).
#[allow(clippy::too_many_arguments)]
pub fn place_turn_tail(
    mut segments: Vec<Value>,
    continuation_records: &[Value],
    injected_notes: &[Value],
    term_content: &str,
    term_think: &str,
    finish_reason: &str,
    trailing_first_tool_index: Option<usize>,
    trailing_batch_live: bool,
    trailing_batch_prose: bool,
    note_kinds: &HashSet<String>,
    note_actions: &HashSet<String>,
    reason_limit: usize,
) -> Vec<Value> {
    // Track the trailing_first_tool via a temporary marker index so insertions
    // before it don't shift our target position!
    let marker_key = "__tofu_trailing_first_tool_marker__";
    if let Some(ti) = trailing_first_tool_index {
        if let Some(obj) = segments.get_mut(ti).and_then(Value::as_object_mut) {
            obj.insert(marker_key.to_string(), Value::Bool(true));
        }
    }

    insert_continuation_prose_segments(&mut segments, continuation_records);
    segments = merge_injected_note_segments(
        segments,
        injected_notes,
        note_kinds,
        note_actions,
        reason_limit,
    );

    let mut terminal_segments: Vec<Value> = Vec::new();
    if !term_think.is_empty() {
        terminal_segments.push(json!({
            "type": SEG_THINKING,
            "text": term_think,
            "blockId": "thinking:terminal",
            "deliverable": false,
            "terminal": true,
        }));
    }
    if !term_content.is_empty() {
        let mut m = Map::new();
        m.insert("type".into(), Value::String(SEG_TEXT.into()));
        m.insert("text".into(), Value::String(term_content.into()));
        m.insert("blockId".into(), Value::String("text:terminal".into()));
        m.insert("deliverable".into(), Value::Bool(true));
        m.insert("terminal".into(), Value::Bool(true));
        if RESUMABLE_FINISH_REASONS.contains(&finish_reason) {
            m.insert("resumable".into(), Value::Bool(true));
        }
        terminal_segments.push(Value::Object(m));
    }

    let mut insert_at: Option<usize> = None;
    for (i, seg) in segments.iter_mut().enumerate() {
        if let Some(obj) = seg.as_object_mut() {
            if obj.remove(marker_key).is_some() {
                insert_at = Some(i);
            }
        }
    }

    if !terminal_segments.is_empty()
        && trailing_first_tool_index.is_some()
        && trailing_batch_live
        && !trailing_batch_prose
    {
        let pos = insert_at.unwrap_or(segments.len());
        for (offset, seg) in terminal_segments.into_iter().enumerate() {
            segments.insert(pos + offset, seg);
        }
    } else {
        segments.extend(terminal_segments);
    }

    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_synthetic_and_serde_roundtrip() {
        let synth = json!({"_inboxInject": true, "roundNum": 9000001});
        assert!(is_synthetic_inbox_round(&synth));
        let real = json!({
            "toolCallId": "tc1",
            "toolName": "read_files",
            "toolArgs": "{\"path\":\"a.py\"}",
            "toolContent": "hello",
            "status": "done",
            "llmRound": 0,
            "attemptId": "att-1"
        });
        assert!(!is_synthetic_inbox_round(&real));
        let seg = tool_use_segment_from_round(&real, 0, true);
        let thin = segments_to_json(&[seg]);
        assert!(thin[0].get("_round").is_none());
        let (rehydrated, unmatched) = rehydrate_segments(&thin, &[synth, real.clone()]);
        assert_eq!(unmatched, 0);
        assert_eq!(rehydrated[0].get("_round"), Some(&real));
    }

    #[test]
    fn test_derive_and_edit() {
        let segs = vec![
            json!({"type": "thinking", "text": "hmm", "terminal": true}),
            json!({"type": "text", "text": "intro", "deliverable": false}),
            json!({"type": "text", "text": "answer", "deliverable": true, "terminal": true}),
        ];
        assert_eq!(derive_content(&segs), "answer");
        assert_eq!(derive_thinking(&segs), "hmm");
        assert!(apply_edited_deliverable(&segs, "answer").is_none());
        let edited = apply_edited_deliverable(&segs, "new answer").unwrap();
        assert_eq!(derive_content(&edited), "new answer");
    }

    #[test]
    fn test_note_placement_and_live_pretool_tail() {
        let r0 = json!({
            "toolCallId": "tc1",
            "toolName": "read_files",
            "toolArgs": "{}",
            "status": "searching",
            "llmRound": 0
        });
        let (segs, emitted) = build_round_segments(&r0, 0, 0, true, false);
        assert!(!emitted);
        let kinds: HashSet<String> = ["intent-stall".to_string()].into_iter().collect();
        let actions: HashSet<String> = ["prompt".to_string()].into_iter().collect();
        let out = place_turn_tail(
            segs,
            &[],
            &[json!({"llmRound": 0, "kind": "intent-stall", "text": "keep going"})],
            "Let me read the file.",
            "",
            "",
            Some(0),
            true,
            false,
            &kinds,
            &actions,
            200,
        );
        // Note anchors before round 0 tool; live pre-tool prose moves ahead of the tool card.
        assert_eq!(out[0]["type"], "system_note");
        assert_eq!(out[1]["type"], "text");
        assert_eq!(out[1]["text"], "Let me read the file.");
        assert_eq!(out[2]["type"], "tool_use");
    }
}
