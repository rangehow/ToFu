//! Archived Turn segment assembly and injected system-note placement.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::util::is_truthy;

const SEG_THINKING: &str = "thinking";
const SEG_TEXT: &str = "text";
const SEG_TOOL_USE: &str = "tool_use";
pub const SEG_SYSTEM_NOTE: &str = "system_note";

const SUPERSEDED_PROVIDER_ATTEMPT_FIELD: &str = "_providerAttemptDiscarded";

const SYNTHETIC_INBOX_MARKERS: &[&str] = &[
    "_inboxInject",
    "_peerInject",
    "_userSteerInject",
    "_stallNudge",
    "_programSynthetic",
];

const RESUMABLE_FINISH_REASONS: &[&str] = &[
    "interrupted",
    "server_offline",
    "premature_close",
    "length",
    "aborted",
];

const LIVE_ROUND_STATUSES: &[&str] = &[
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

fn is_synthetic_inbox_round(round: &Value) -> bool {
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
enum LlmRoundId {
    Int(i64),
    Str(String),
}

impl LlmRoundId {
    fn to_value(&self) -> Value {
        match self {
            LlmRoundId::Int(i) => json!(i),
            LlmRoundId::Str(s) => Value::String(s.clone()),
        }
    }

    fn display_str(&self) -> String {
        match self {
            LlmRoundId::Int(i) => i.to_string(),
            LlmRoundId::Str(s) => s.clone(),
        }
    }
}

fn execution_llm_round(value: &Value) -> Option<LlmRoundId> {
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

fn execution_identity(value: &Value) -> (String, String) {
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
enum BaseBatchKey {
    Llm(String, LlmRoundId),
    Position(String, usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BatchKey {
    base: BaseBatchKey,
    occurrence: usize,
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

fn execution_batch_keys(values: &[Value]) -> Vec<(usize, BatchKey)> {
    let mut occurrence_counts: HashMap<BaseBatchKey, usize> = HashMap::new();
    let mut keys = Vec::with_capacity(values.len());
    let mut previous_base: Option<BaseBatchKey> = None;
    let mut previous_value: Option<&Value> = None;
    let mut current_key: Option<BatchKey> = None;
    let mut current_has_tool = false;

    for (position, value) in values.iter().enumerate() {
        // Only visible rounds advance the batch. Legacy block IDs still use the
        // original archive position, including gaps left by skipped rows.
        if !value.is_object() || is_synthetic_inbox_round(value) {
            continue;
        }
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

        keys.push((position, current_key.clone().expect("initialized")));
        current_has_tool = current_has_tool || is_tool_carrier(value);
        previous_base = Some(base);
        previous_value = Some(value);
    }

    keys
}

fn model_batch_block_suffix(llm_round: &LlmRoundId, attempt_id: &str, task_id: &str) -> String {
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

fn round_block_suffix(round_dict: &Value, position: usize) -> String {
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

fn tool_block_id(round_dict: &Value, position: usize) -> String {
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

fn is_superseded_provider_attempt_round(round_dict: &Value) -> bool {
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

fn tool_use_segment_from_round(round_dict: &Value, position: usize) -> Value {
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
        let blocks = &self.blocks;
        let thresholds = &mut self.thresholds;
        let maxima = self.scope_maxima.entry(scope_key).or_insert_with(|| {
            let base = thresholds
                .get_or_insert_with(|| blocks.iter().map(note_anchor_threshold).collect());
            let has_scope = is_truthy(note_attempt) || is_truthy(note_task);
            let mut running = Vec::with_capacity(base.len());
            let mut cur_max = AnchorThreshold::Never;
            for (block, &thr) in blocks.iter().zip(base.iter()) {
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
            running
        });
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

/// Merge injected system-note segments into an existing segment timeline in round order.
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

        let target = placement
            .get_or_insert_with(|| NotePlacement::new(segs_opt.take().unwrap_or_default()));
        target.place(Value::Object(note_seg), lr);
    }
    match placement {
        Some(p) => p.merged(),
        None => segs_opt.unwrap_or_default(),
    }
}

fn build_round_segments(
    round_dict: &Value,
    idx: usize,
    occurrence: usize,
    new_batch: bool,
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

    segments.push(tool_use_segment_from_round(round_dict, idx));
    (segments, batch_emitted_prose)
}

fn place_terminal_tail(
    mut segments: Vec<Value>,
    term_content: &str,
    term_think: &str,
    finish_reason: &str,
    trailing_first_tool_index: Option<usize>,
    trailing_batch_live: bool,
    trailing_batch_prose: bool,
) -> Vec<Value> {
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

    if !terminal_segments.is_empty()
        && trailing_first_tool_index.is_some()
        && trailing_batch_live
        && !trailing_batch_prose
    {
        let pos = trailing_first_tool_index.unwrap_or(segments.len());
        for (offset, seg) in terminal_segments.into_iter().enumerate() {
            segments.insert(pos + offset, seg);
        }
    } else {
        segments.extend(terminal_segments);
    }

    segments
}

/// Assemble the historical public blocks from borrowed, normalized round rows.
pub fn assemble_archived_rounds_and_tail(
    rounds: &[Value],
    content: &str,
    thinking: &str,
) -> Vec<Value> {
    let mut segments_out: Vec<Value> = Vec::new();
    let mut previous_batch_key: Option<BatchKey> = None;
    let mut trailing_first_tool_index: Option<usize> = None;
    let mut trailing_batch_live = false;
    let mut trailing_batch_prose = false;

    for (idx, batch_key) in execution_batch_keys(rounds) {
        let r = &rounds[idx];
        let occurrence = batch_key.occurrence;
        let new_batch = previous_batch_key.as_ref() != Some(&batch_key);
        if new_batch {
            previous_batch_key = Some(batch_key);
        }
        let (round_segs, batch_emitted_prose) = build_round_segments(r, idx, occurrence, new_batch);
        segments_out.extend(round_segs);
        if new_batch {
            trailing_first_tool_index = Some(segments_out.len() - 1);
            trailing_batch_live = false;
            trailing_batch_prose = batch_emitted_prose;
        }
        if r.get("status")
            .and_then(Value::as_str)
            .is_some_and(|st| LIVE_ROUND_STATUSES.contains(&st))
        {
            trailing_batch_live = true;
        }
    }

    if !content.is_empty() || !thinking.is_empty() {
        segments_out = place_terminal_tail(
            segments_out,
            content,
            thinking,
            "",
            trailing_first_tool_index,
            trailing_batch_live,
            trailing_batch_prose,
        );
    }

    segments_out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_ids(segments: &[Value]) -> Vec<&str> {
        segments
            .iter()
            .map(|s| s["blockId"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn assembles_archived_rounds_and_places_injected_notes() {
        let rounds = vec![
            json!({"_inboxInject": true, "roundNum": 9000001}),
            json!({
                "toolCallId": "tc1",
                "toolName": "read_files",
                "toolArgs": "{}",
                "status": "searching",
                "llmRound": 0
            }),
        ];
        let segs = assemble_archived_rounds_and_tail(&rounds, "Let me read the file.", "");
        assert_eq!(segs.len(), 2);
        // Live trailing tool without pre-tool prose moves terminal text ahead of tool_use.
        assert_eq!(segs[0]["type"], "text");
        assert_eq!(segs[0]["text"], "Let me read the file.");
        assert_eq!(segs[1]["type"], "tool_use");

        let kinds: HashSet<String> = ["intent-stall".to_string()].into_iter().collect();
        let actions: HashSet<String> = ["prompt".to_string()].into_iter().collect();
        let merged = merge_injected_note_segments(
            segs,
            &[json!({"llmRound": 0, "kind": "intent-stall", "text": "keep going"})],
            &kinds,
            &actions,
            160,
        );
        assert_eq!(merged[0]["type"], SEG_SYSTEM_NOTE);
        assert_eq!(merged[1]["type"], "text");
        assert_eq!(merged[2]["type"], "tool_use");
    }

    #[test]
    fn archived_tail_stays_outside_a_tool_batch_across_interruption_and_recovery() {
        let mut rounds = [
            json!({
                "attemptId": "a", "llmRound": 1, "roundNum": 1,
                "toolCallId": "read", "status": "done"
            }),
            json!({"_programSynthetic": true, "_programCallId": "program", "roundNum": 2}),
            json!({
                "attemptId": "a", "llmRound": 1, "roundNum": 3,
                "toolCallId": "check", "status": "executing"
            }),
        ];

        let interrupted = assemble_archived_rounds_and_tail(&rounds, "Checking", "plan");
        assert_eq!(
            block_ids(&interrupted),
            [
                "thinking:terminal",
                "text:terminal",
                "tool:read",
                "tool:check"
            ]
        );

        rounds[2]["status"] = json!("done");
        rounds[2]["toolContent"] = json!("ok");
        let recovered = assemble_archived_rounds_and_tail(&rounds, "Checked", "result");
        assert_eq!(
            block_ids(&recovered),
            [
                "tool:read",
                "tool:check",
                "thinking:terminal",
                "text:terminal"
            ]
        );
        assert_eq!(recovered[1]["result"]["content"], "ok");
        assert_eq!(recovered[3]["text"], "Checked");
    }

    #[test]
    fn skipped_rows_preserve_restart_occurrences_and_legacy_positions() {
        let rounds = [
            json!({"llmRound": 0, "roundNum": 1, "toolCallId": "first"}),
            Value::Null,
            json!({"_userSteerInject": true, "llmRound": 0, "roundNum": 9000001}),
            json!({"llmRound": 0, "roundNum": 2, "toolCallId": "second"}),
            json!({
                "llmRound": 0, "roundNum": 1, "toolCallId": "retry", "assistantContent": "Resuming"
            }),
            json!({"assistantContent": "Legacy"}),
        ];
        let segments = assemble_archived_rounds_and_tail(&rounds, "", "");
        assert_eq!(
            block_ids(&segments),
            [
                "tool:first",
                "tool:second",
                "text:llm-0:occurrence-1",
                "tool:retry",
                "text:legacy-5",
                "tool:legacy-5",
            ]
        );
    }

    #[test]
    fn groups_batches_handles_restarts_superseded_and_hidden_model_text() {
        let rounds = vec![
            Value::Null,
            json!({"_peerInject": true}),
            json!({"_userSteerInject": true}),
            json!({"_stallNudge": true}),
            json!({"_programSynthetic": true}),
            // Batch 1 (attempt a1, llmRound 0): thinking + signature + assistantContent + tool
            json!({
                "attemptId": "a1",
                "taskId": "task-1",
                "llmRound": 0,
                "roundNum": 1,
                "thinking": "plan",
                "thinkingSignature": "sig-1",
                "assistantContent": "step 1",
                "assistantModelContent": "step 1 full",
                "toolCallId": "tc1",
                "toolName": "read_files",
                "toolArgs": "{\"path\":\"a.rs\"}",
                "toolContent": "body",
                "toolModelContent": "model body",
                "status": "done"
            }),
            // Same batch (same attemptId + llmRound 0) must NOT duplicate thinking/text prose.
            json!({
                "attemptId": "a1",
                "taskId": "task-1",
                "llmRound": 0,
                "roundNum": 2,
                "thinking": "should not repeat",
                "assistantContent": "should not repeat",
                "toolCallId": "tc2",
                "toolName": "grep_search",
                "toolArgs": "{}",
                "status": "superseded"
            }),
            // Unscoped round 1 with hidden modelText only (empty assistantContent).
            json!({
                "attemptId": "@dispatching:ignored",
                "llmRound": 1,
                "roundNum": 3,
                "assistantContent": "",
                "assistantModelContent": "hidden model text",
                "toolCallId": "tc3",
                "toolName": "run_command",
                "toolContent": "ok",
                "status": "superseded"
            }),
            // Unscoped counter restart (roundNum <= prev roundNum) starts occurrence-1.
            json!({
                "llmRound": 1,
                "roundNum": 1,
                "assistantContent": "restarted batch",
                "toolCallId": "tc4",
                "toolName": "write_file",
                "status": "done",
                "_providerAttemptDiscarded": true
            }),
        ];

        let segs = assemble_archived_rounds_and_tail(&rounds, "Final answer", "Final thought");
        // Batch 1: thinking + text + tc1 + tc2 (superseded without content -> discarded=true)
        assert_eq!(segs[0]["type"], "thinking");
        assert_eq!(segs[0]["blockId"], "thinking:attempt-a1:llm-0");
        assert_eq!(segs[0]["signature"], "sig-1");
        assert_eq!(segs[1]["type"], "text");
        assert_eq!(segs[1]["modelText"], "step 1 full");
        assert_eq!(segs[2]["type"], "tool_use");
        assert_eq!(segs[2]["blockId"], "tool:tc1");
        assert_eq!(segs[2]["result"]["modelContent"], "model body");
        assert!(segs[2].get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD).is_none());

        assert_eq!(segs[3]["blockId"], "tool:tc2");
        assert_eq!(segs[3][SUPERSEDED_PROVIDER_ATTEMPT_FIELD], true);

        // Batch 2 (unscoped @dispatching ignored): hidden modelText text segment + tc3 (superseded WITH toolContent -> NOT discarded).
        assert_eq!(segs[4]["type"], "text");
        assert_eq!(segs[4]["text"], "");
        assert_eq!(segs[4]["modelText"], "hidden model text");
        assert_eq!(segs[4]["blockId"], "text:llm-1");
        assert_eq!(segs[5]["blockId"], "tool:tc3");
        assert!(segs[5].get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD).is_none());

        // Batch 3 (counter restart -> occurrence-1) + tc4 (explicit _providerAttemptDiscarded).
        assert_eq!(segs[6]["blockId"], "text:llm-1:occurrence-1");
        assert_eq!(segs[7]["blockId"], "tool:tc4");
        assert_eq!(segs[7][SUPERSEDED_PROVIDER_ATTEMPT_FIELD], true);

        // Non-live trailing batch appends terminal thinking and terminal text at end.
        let n = segs.len();
        assert_eq!(segs[n - 2]["blockId"], "thinking:terminal");
        assert_eq!(segs[n - 2]["terminal"], true);
        assert_eq!(segs[n - 1]["blockId"], "text:terminal");
        assert_eq!(segs[n - 1]["deliverable"], true);
    }

    #[test]
    fn merge_injected_notes_orders_by_round_updates_idempotently_and_isolates_scopes() {
        let base = vec![
            json!({"type": "tool_use", "blockId": "tool:1", "llmRound": 0, "attemptId": "a1"}),
            json!({"type": "tool_use", "blockId": "tool:2", "llmRound": 1, "attemptId": "a1"}),
            json!({"type": "tool_use", "blockId": "tool:3", "llmRound": 0, "attemptId": "a2"}),
            json!({"type": "text", "blockId": "text:terminal", "terminal": true, "text": "done"}),
        ];
        let kinds: HashSet<String> = ["intent-stall".to_string()].into_iter().collect();
        let actions: HashSet<String> = ["prompt".to_string(), "pause".to_string()]
            .into_iter()
            .collect();

        // Empty notes returns segments verbatim.
        assert_eq!(
            merge_injected_note_segments(base.clone(), &[], &kinds, &actions, 10),
            base
        );

        let notes = vec![
            Value::Null,
            json!({"kind": "intent-stall", "text": "   "}), // blank skipped
            // Unknown kind/action fall back; reason truncates to 5 chars; scoped to a1 llmRound 0 -> anchors before llmRound 1 (index 1, wait: round 0 block has threshold Round(1), so r=0 < 1 anchors before tool:1!).
            json!({
                "kind": "unknown-kind",
                "action": "unknown-action",
                "text": "note-a1-r1",
                "reason": "123456789",
                "blockId": "n-1",
                "llmRound": 1,
                "attemptId": "a1"
            }),
            // Duplicate blockId + attemptId updates in place without duplicating.
            json!({
                "kind": "intent-stall",
                "action": "pause",
                "text": "note-a1-r1-updated",
                "reason": "short",
                "blockId": "n-1",
                "llmRound": 1,
                "attemptId": "a1"
            }),
            // Note with llmRound=None anchors immediately before terminal segment.
            json!({
                "kind": "intent-stall",
                "text": "before-terminal",
                "blockId": "n-term"
            }),
            // Note scoped to attempt a2 llmRound 0 ignores a1 blocks and anchors right before tool:3.
            json!({
                "kind": "intent-stall",
                "text": "note-a2-r0",
                "blockId": "n-a2",
                "llmRound": 0,
                "attemptId": "a2"
            }),
        ];

        let merged = merge_injected_note_segments(base, &notes, &kinds, &actions, 5);
        let ids: Vec<&str> = merged
            .iter()
            .map(|s| s["blockId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "tool:1",
                "n-1",
                "tool:2",
                "n-a2",
                "tool:3",
                "n-term",
                "text:terminal"
            ]
        );
        // Verify in-place update + truncation + fallback defaults.
        assert_eq!(merged[1]["text"], "note-a1-r1-updated");
        assert_eq!(merged[1]["noteKind"], "intent-stall");
        assert_eq!(merged[1]["action"], "pause");
        assert_eq!(merged[1]["reason"], "short");
        assert_eq!(merged[5]["noteKind"], "intent-stall");
        assert_eq!(merged[5]["action"], "prompt");
    }
}
