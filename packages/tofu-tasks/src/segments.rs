//! Archived Turn segment assembly and injected system-note placement.

use std::collections::{HashMap, HashSet};

use crate::util::is_truthy;
use serde_json::{json, Map, Value};
use tofu_contracts::turn_segments::{
    build_round_segments as build_contract_round_segments,
    execution_batch_keys as contract_execution_batch_keys,
    execution_identity as contract_execution_identity,
    execution_llm_round as contract_execution_llm_round,
    round_block_suffix as contract_round_block_suffix, BatchKey, LIVE_ROUND_STATUSES,
    SUPERSEDED_PROVIDER_ATTEMPT_FIELD,
};

const SEG_THINKING: &str = "thinking";
const SEG_TEXT: &str = "text";
const SEG_TOOL_USE: &str = "tool_use";
pub const SEG_SYSTEM_NOTE: &str = "system_note";

const RESUMABLE_FINISH_REASONS: &[&str] = &[
    "interrupted",
    "truncated",
    "server_offline",
    "premature_close",
    "length",
    "aborted",
];

const MAX_SAFE_INT: i64 = 9_007_199_254_740_991;

fn execution_llm_round(value: &Value) -> Option<Value> {
    value.as_object().and_then(contract_execution_llm_round)
}

fn execution_identity(value: &Value) -> (String, String) {
    value
        .as_object()
        .map(contract_execution_identity)
        .unwrap_or_default()
}

fn round_block_suffix(round_dict: &Value, position: usize) -> String {
    round_dict
        .as_object()
        .map(|obj| contract_round_block_suffix(obj, position))
        .unwrap_or_else(|| format!("legacy-{position}"))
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
    if tofu_contracts::turn_segments::is_superseded_provider_attempt_round(obj) {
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
    if obj.get("toolContent").is_some_and(|v| !v.is_null()) {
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
        execution_llm_round(round_dict).unwrap_or(Value::Null),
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
    let Some(round_obj) = round_dict.as_object() else {
        return (vec![tool_use_segment_from_round(round_dict, idx)], false);
    };
    let (segs, batch_emitted_prose) =
        build_contract_round_segments(round_obj, idx, occurrence, new_batch, |_, pos| {
            match tool_use_segment_from_round(round_dict, pos) {
                Value::Object(map) => map,
                _ => Map::new(),
            }
        });
    (
        segs.into_iter().map(Value::Object).collect(),
        batch_emitted_prose,
    )
}

#[allow(clippy::too_many_arguments)]
fn place_terminal_tail(
    mut segments: Vec<Value>,
    term_content: &str,
    term_think: &str,
    finish_reason: &str,
    thinking_signature: Option<&str>,
    assistant_model_content: Option<&str>,
    trailing_first_tool_index: Option<usize>,
    trailing_batch_live: bool,
    trailing_batch_prose: bool,
) -> Vec<Value> {
    let mut terminal_segments: Vec<Value> = Vec::new();
    if !term_think.is_empty() {
        let mut m = Map::new();
        m.insert("type".into(), Value::String(SEG_THINKING.into()));
        m.insert("text".into(), Value::String(term_think.into()));
        m.insert("blockId".into(), Value::String("thinking:terminal".into()));
        m.insert("deliverable".into(), Value::Bool(false));
        m.insert("terminal".into(), Value::Bool(true));
        if let Some(sig) = thinking_signature.filter(|s| !s.is_empty()) {
            m.insert("signature".into(), Value::String(sig.to_owned()));
        }
        terminal_segments.push(Value::Object(m));
    }
    let model_text = assistant_model_content.filter(|s| !s.is_empty());
    if !term_content.is_empty() || model_text.is_some() {
        let mut m = Map::new();
        m.insert("type".into(), Value::String(SEG_TEXT.into()));
        m.insert("text".into(), Value::String(term_content.into()));
        if let Some(mt) = model_text {
            m.insert("modelText".into(), Value::String(mt.to_owned()));
        }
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
    assemble_archived_rounds_and_tail_with_finish_reason(rounds, content, thinking, "")
}

/// Assemble historical public blocks while threading terminal `finish_reason`
/// so resumable terminal tails (`interrupted`, `truncated`, `length`, etc.)
/// preserve `resumable: true`.
pub fn assemble_archived_rounds_and_tail_with_finish_reason(
    rounds: &[Value],
    content: &str,
    thinking: &str,
    finish_reason: &str,
) -> Vec<Value> {
    assemble_archived_rounds_and_tail_with_metadata(
        rounds,
        content,
        thinking,
        finish_reason,
        None,
        None,
    )
}

/// Assemble historical public blocks while preserving terminal `finish_reason`,
/// `thinkingSignature`, and `assistantModelContent`.
pub fn assemble_archived_rounds_and_tail_with_metadata(
    rounds: &[Value],
    content: &str,
    thinking: &str,
    finish_reason: &str,
    thinking_signature: Option<&str>,
    assistant_model_content: Option<&str>,
) -> Vec<Value> {
    let mut segments_out: Vec<Value> = Vec::new();
    let mut previous_batch_key: Option<BatchKey> = None;
    let mut trailing_first_tool_index: Option<usize> = None;
    let mut trailing_batch_live = false;
    let mut trailing_batch_prose = false;

    for (idx, _round, batch_key) in contract_execution_batch_keys(rounds) {
        let r = &rounds[idx];
        let occurrence = batch_key.1;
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

    let has_model_content = assistant_model_content.is_some_and(|s| !s.is_empty());
    if !content.is_empty() || !thinking.is_empty() || has_model_content {
        segments_out = place_terminal_tail(
            segments_out,
            content,
            thinking,
            finish_reason,
            thinking_signature,
            assistant_model_content,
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

    fn assert_archived_case(name: &str) -> Vec<Value> {
        let cases: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/archived_turn_segments.json"
        ))
        .unwrap();
        let case = &cases[name];
        let projection = &case["projection"];
        let segments = assemble_archived_rounds_and_tail(
            projection["toolRounds"].as_array().unwrap(),
            projection["content"].as_str().unwrap(),
            projection["thinking"].as_str().unwrap(),
        );
        assert_eq!(json!(block_ids(&segments)), case["blockIds"], "{name}");
        segments
    }

    #[test]
    fn archived_turn_segments_across_interruption_and_recovery() {
        let interrupted = assert_archived_case("interrupted");
        assert_eq!(interrupted[1]["text"], "Checking");

        let recovered = assert_archived_case("recovered");
        assert_eq!(recovered[1]["result"]["content"], "ok");
        assert_eq!(recovered[3]["text"], "Checked");
    }

    #[test]
    fn archived_turn_segments_keep_running_tool_narration_before_the_batch() {
        assert_archived_case("runningAfterGap");
    }

    #[test]
    fn archived_turn_segments_preserve_restart_occurrences_and_legacy_positions() {
        assert_archived_case("restart");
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

    #[test]
    fn superseded_round_matches_status_and_badge_and_preserves_signature_and_resumable_finish() {
        let rounds = vec![
            json!({
                "toolCallId": "tc-status",
                "toolName": "read_file",
                "toolArgs": "{}",
                "status": "superseded",
                "llmRound": 0
            }),
            json!({
                "toolCallId": "tc-badge",
                "toolName": "read_file",
                "toolArgs": "{}",
                "status": "done",
                "results": [{"badge": "superseded"}],
                "llmRound": 1
            }),
            json!({
                "toolCallId": "tc-real",
                "toolName": "read_file",
                "toolArgs": "{}",
                "status": "done",
                "toolContent": "actual output",
                "results": [{"badge": "superseded"}],
                "thinking": "round thought",
                "thinkingSignature": "sig-round-1",
                "assistantContent": "visible prose",
                "assistantModelContent": "model prose",
                "llmRound": 2
            }),
        ];
        let segs = assemble_archived_rounds_and_tail_with_metadata(
            &rounds,
            "partial tail",
            "final thought",
            "interrupted",
            Some("sig-terminal"),
            Some("model tail"),
        );
        let tc_status = segs
            .iter()
            .find(|s| s["id"] == "tc-status")
            .expect("tc-status");
        let tc_badge = segs
            .iter()
            .find(|s| s["id"] == "tc-badge")
            .expect("tc-badge");
        let tc_real = segs.iter().find(|s| s["id"] == "tc-real").expect("tc-real");
        assert_eq!(tc_status[SUPERSEDED_PROVIDER_ATTEMPT_FIELD], json!(true));
        assert_eq!(tc_badge[SUPERSEDED_PROVIDER_ATTEMPT_FIELD], json!(true));
        assert!(tc_real.get(SUPERSEDED_PROVIDER_ATTEMPT_FIELD).is_none());

        let round_think = segs
            .iter()
            .find(|s| s["type"] == SEG_THINKING && s["blockId"] != "thinking:terminal")
            .expect("round thinking");
        assert_eq!(round_think["signature"], "sig-round-1");
        let round_text = segs
            .iter()
            .find(|s| s["type"] == SEG_TEXT && s["blockId"] != "text:terminal")
            .expect("round text");
        assert_eq!(round_text["modelText"], "model prose");

        let term_think = segs
            .iter()
            .find(|s| s["blockId"] == "thinking:terminal")
            .expect("terminal thinking");
        assert_eq!(term_think["signature"], "sig-terminal");
        let term_text = segs
            .iter()
            .find(|s| s["blockId"] == "text:terminal")
            .expect("terminal text");
        assert_eq!(term_text["modelText"], "model tail");
        assert_eq!(term_text["resumable"], json!(true));

        let non_resumable =
            assemble_archived_rounds_and_tail_with_finish_reason(&[], "finished", "", "stop");
        assert!(non_resumable[0].get("resumable").is_none());
    }
}
