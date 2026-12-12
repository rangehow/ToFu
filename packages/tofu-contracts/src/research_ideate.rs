//! Research ideation dispatch ledger for both storage authorities.
//!
//! The ideate stage runs one generation call plus one novelty-judge call per
//! prepared candidate against the run's existing model budget. Every physical
//! model call continues the Survey journal (`research.discovery` ModelJournal
//! on the `research.runs.v1` budget key prefix): same producer (the Survey
//! map nonce), monotonically increasing attempt ordinals, and cumulative
//! account-observed tokens. Storage verifies journal accounting, usage
//! arithmetic, sequential slots and the final artifact shape; the resident
//! executor owns candidate preparation and judging semantics.
//!
//! Finalize is the first point where the Survey stage artifact is
//! materialized: storage recomputes it from the retained, verified synthesis
//! candidate (never from executor-supplied survey text), writes the ideate
//! stage, freezes `evaluation_plan_v1` for the review dispatch, and marks
//! progress `ideate/stage_done` as `PublicationEvidence::from_ideation`
//! requires.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::research_discovery::ModelJournal;
use crate::research_discovery_birth::{self as birth, BirthRequest, PLAN};
use crate::research_review_dispatch::JournalWrite;
use crate::research_survey_map::{self as survey_map, retained_synthesis_candidate};

pub const PROTOCOL: &str = "research-ideate-dispatch/v1";
pub const JOB_KIND: &str = "research-ideate";
pub const STATE: &str = "ideate_dispatch_v1";

/// Stage checkpoint contracts, identical to the STAGES table in
/// `research_discovery` (survey = index 1, ideate = index 2).
pub const SURVEY_CONTRACT: &str =
    "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293";
pub const IDEATE_CONTRACT: &str =
    "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437";

pub fn ideate_job_id(owner: u64, task: &str) -> String {
    format!("research-ideate:{owner}:{task}")
}

fn lower_hex(value: &str, bytes: usize) -> bool {
    value.len() == 2 * bytes
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchCommand {
    pub version: u64,
    pub producer_id: String,
    pub transition: Transition,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    ReserveGenerate(ReserveCall),
    SettleGenerate(SettleCall),
    ReserveJudge(ReserveJudgeCall),
    SettleJudge(SettleJudgeCall),
    Finalize(FinalizeCall),
}

impl Transition {
    pub fn is_settlement(&self) -> bool {
        matches!(
            self,
            Transition::SettleGenerate(_) | Transition::SettleJudge(_) | Transition::Finalize(_)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReserveCall {
    pub request_digest: String,
    pub nonce: String,
    pub reserved_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettleCall {
    pub request_digest: String,
    pub nonce: String,
    pub attempt_ordinal: u64,
    pub model: String,
    pub response: Value,
    pub usage: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReserveJudgeCall {
    pub slot: u8,
    #[serde(flatten)]
    pub call: ReserveCall,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettleJudgeCall {
    pub slot: u8,
    #[serde(flatten)]
    pub settle: SettleCall,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeCall {
    pub ideate_artifact: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettledCall {
    pub model: String,
    pub response: Value,
    pub usage: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallSlot {
    pub request_digest: String,
    pub nonce: String,
    pub reserved_tokens: u64,
    pub attempt_ordinal: u64,
    pub settlement: Option<SettledCall>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdeateState {
    pub schema_version: u64,
    pub producer_id: String,
    pub binding_sha256: String,
    pub base_ordinal: u64,
    pub base_tokens: u64,
    pub consumed_tokens: u64,
    pub generation: Option<CallSlot>,
    pub judges: Vec<CallSlot>,
    pub finalized: bool,
}

impl IdeateState {
    fn journal_row(
        &self,
        slot: &CallSlot,
        phase: &str,
        reported: u64,
        observed: u64,
    ) -> JournalWrite {
        JournalWrite {
            ordinal: slot.attempt_ordinal,
            key_phase: if phase == "dispatch_intent" {
                "dispatch_intent"
            } else {
                "terminal"
            },
            value: json!({
                "schema_version":1,
                "binding_sha256":self.binding_sha256,
                "producer_id":self.producer_id,
                "attempt_ordinal":slot.attempt_ordinal,
                "attempt_task_id":format!("research-ideate:{}", slot.request_digest),
                "phase":phase,
                "usage_complete":phase=="settled",
                "reserved_tokens":slot.reserved_tokens,
                "reported_tokens":reported,
                "account_observed_tokens":observed,
            }),
        }
    }

    fn expected_rows(&self) -> Vec<JournalWrite> {
        let mut rows = Vec::new();
        let mut consumed = self.base_tokens;
        let mut push = |slot: &CallSlot, rows: &mut Vec<JournalWrite>| {
            rows.push(self.journal_row(slot, "dispatch_intent", 0, consumed));
            if let Some(settled) = &slot.settlement {
                let tokens = settled.usage["total_tokens"].as_u64().unwrap_or(0);
                consumed = consumed.saturating_add(tokens);
                rows.push(self.journal_row(slot, "settled", tokens, consumed));
            }
        };
        if let Some(generation) = &self.generation {
            push(generation, &mut rows);
        }
        for judge in &self.judges {
            push(judge, &mut rows);
        }
        rows
    }
}

pub struct FinalizeData {
    pub survey_stage: Value,
    pub ideate_stage: Value,
    pub evaluation_plan: Value,
}

pub struct IdeateLedger {
    binding: String,
    request: BirthRequest,
    max_tokens: Option<u64>,
    deadline: Option<f64>,
    journal: ModelJournal,
    state: Option<IdeateState>,
    expected_rows: Vec<JournalWrite>,
    native_cursor: usize,
    survey_candidate: Option<(Value, Vec<String>)>,
}

impl IdeateLedger {
    pub fn load(
        owner: u64,
        task: &str,
        run: &Value,
        budget: &Value,
        hash: impl Fn(&[u8]) -> String,
    ) -> Option<Self> {
        let request = survey_map::admission(task, run)?;
        let plan = &run["checkpoint"][PLAN];
        let binding = hash(&birth::sorted_bytes(budget.clone()));
        let identity = json!({
            "created_at":run["created_at"],"direction":run["direction"],"lang":run["lang"],
            "request":run["request"],"task_id":task
        });
        if budget["schema_version"] != 1
            || budget["owner_user_id"] != owner
            || budget["task_id"] != task
            || budget["source_identity_sha256"] != hash(&birth::sorted_bytes(identity))
            || plan["budget_binding_digest"] != binding
        {
            return None;
        }
        let limits = budget["execution_limits"].as_object()?;
        if limits.len() != 3 || !limits.get("max_tool_calls")?.is_null() {
            return None;
        }
        let max_tokens = match limits.get("max_tokens")? {
            Value::Null => None,
            value => Some(value.as_u64()?),
        };
        let deadline = match limits.get("deadline")? {
            Value::Null => None,
            value => Some(value.as_f64().filter(|d| d.is_finite() && *d >= 0.0)?),
        };
        let budget_key = format!("{owner}:{}", hash(task.as_bytes()));
        let state: Option<IdeateState> =
            serde_json::from_value(run["checkpoint"][STATE].clone()).ok();
        if let Some(state) = &state {
            if state.schema_version != 1
                || state.binding_sha256 != binding
                || !lower_hex(&state.producer_id, 16)
            {
                return None;
            }
        }
        Some(Self {
            binding: binding.clone(),
            request,
            max_tokens,
            deadline,
            journal: ModelJournal::new(binding, format!("{budget_key}-")),
            expected_rows: state.as_ref().map_or_else(Vec::new, |s| s.expected_rows()),
            state,
            native_cursor: 0,
            survey_candidate: retained_synthesis_candidate(task, run),
        })
    }

    pub fn observe(&mut self, row: &Value) -> Option<()> {
        let ordinal = row["value"]["attempt_ordinal"].as_u64()?;
        let base = self.state.as_ref().map(|state| state.base_ordinal);
        match base {
            Some(base) if ordinal > base => {
                let expected = self.expected_rows.get(self.native_cursor)?;
                if row["key"] != expected.key(self.journal.key_prefix())
                    || row["value"] != expected.value
                {
                    return None;
                }
                self.native_cursor += 1;
                Some(())
            }
            _ => self.journal.observe(row),
        }
    }

    fn prefix_summary(&self) -> Option<(u64, u64, String)> {
        let summary = self.journal.summary()?;
        if summary.pending || summary.ordinal == 0 || summary.account_max != summary.total {
            return None;
        }
        Some((summary.ordinal, summary.total, summary.producer_id))
    }

    fn check_prefix(&self) -> Option<(u64, u64, String)> {
        let (ordinal, total, producer) = self.prefix_summary()?;
        if let Some(state) = &self.state {
            if ordinal != state.base_ordinal
                || total != state.base_tokens
                || producer != state.producer_id
                || self.native_cursor != self.expected_rows.len()
            {
                return None;
            }
        }
        Some((ordinal, total, producer))
    }

    fn fresh_state(&self, producer_id: &str) -> Option<IdeateState> {
        let (base_ordinal, base_tokens, producer) = self.check_prefix()?;
        if producer != producer_id {
            return None;
        }
        Some(IdeateState {
            schema_version: 1,
            producer_id: producer,
            binding_sha256: self.binding.clone(),
            base_ordinal,
            base_tokens,
            consumed_tokens: base_tokens,
            generation: None,
            judges: Vec::new(),
            finalized: false,
        })
    }

    fn reserve_check(&self, state: &IdeateState, call: &ReserveCall) -> Option<()> {
        if !lower_hex(&call.request_digest, 32)
            || !lower_hex(&call.nonce, 16)
            || call.reserved_tokens == 0
        {
            return None;
        }
        let reserved = state.consumed_tokens.checked_add(call.reserved_tokens)?;
        if self.max_tokens.is_some_and(|max| reserved > max) {
            return None;
        }
        Some(())
    }

    fn deadline_check(&self, now_ms: u64) -> Option<()> {
        if self
            .deadline
            .is_some_and(|deadline| now_ms as f64 / 1000.0 >= deadline)
        {
            None
        } else {
            Some(())
        }
    }

    fn settle_check(&self, slot: &CallSlot, settle: &SettleCall) -> Option<u64> {
        if slot.request_digest != settle.request_digest
            || slot.nonce != settle.nonce
            || slot.attempt_ordinal != settle.attempt_ordinal
            || self.request.model != settle.model
        {
            return None;
        }
        let tokens = settle.usage["total_tokens"].as_u64()?;
        let input = settle.usage["prompt_tokens"].as_u64()?;
        let output = settle.usage["completion_tokens"].as_u64()?;
        if input.checked_add(output) != Some(tokens)
            || !(settle.response.is_object() || settle.response.is_string())
        {
            return None;
        }
        if let Some(calls) = settle.usage.get("calls") {
            if calls.as_u64() != Some(1) {
                return None;
            }
        }
        Some(tokens)
    }

    fn judge_response_ok(response: &Value) -> bool {
        if response
            .as_object()
            .is_some_and(|object| object.contains_key("unusable_response"))
        {
            return true;
        }
        let Some(scores) = response
            .as_object()
            .and_then(|object| object.get("scores"))
            .and_then(Value::as_object)
        else {
            return false;
        };
        ["novelty", "falsifiability", "mechanism_depth", "value"]
            .iter()
            .all(|axis| {
                scores
                    .get(*axis)
                    .and_then(Value::as_i64)
                    .is_some_and(|score| (1..=5).contains(&score))
            })
    }

    pub fn transition(
        &mut self,
        command: DispatchCommand,
        now_ms: u64,
    ) -> Option<(IdeateState, Option<JournalWrite>, Option<FinalizeData>)> {
        self.deadline_check(now_ms)?;
        let mut state = match &self.state {
            Some(state) => {
                self.check_prefix()?;
                if state.producer_id != command.producer_id || state.finalized {
                    return None;
                }
                state.clone()
            }
            None => self.fresh_state(&command.producer_id)?,
        };
        match command.transition {
            Transition::ReserveGenerate(call) => {
                if state.generation.is_some() {
                    let pending = state.generation.as_ref()?;
                    if pending.settlement.is_none()
                        && pending.request_digest == call.request_digest
                        && pending.nonce == call.nonce
                        && pending.reserved_tokens == call.reserved_tokens
                    {
                        return Some((state, None, None));
                    }
                    return None;
                }
                self.reserve_check(&state, &call)?;
                let slot = CallSlot {
                    attempt_ordinal: state.base_ordinal.checked_add(1)?,
                    request_digest: call.request_digest,
                    nonce: call.nonce,
                    reserved_tokens: call.reserved_tokens,
                    settlement: None,
                };
                let row = state.journal_row(&slot, "dispatch_intent", 0, state.consumed_tokens);
                state.generation = Some(slot);
                Some((state, Some(row), None))
            }
            Transition::SettleGenerate(settle) => {
                let already = state
                    .generation
                    .as_ref()?
                    .settlement
                    .as_ref()
                    .map(|existing| {
                        existing.model == settle.model
                            && existing.response == settle.response
                            && existing.usage == settle.usage
                    })
                    .unwrap_or(false);
                if state.generation.as_ref()?.settlement.is_some() {
                    return already.then(|| (state.clone(), None, None));
                }
                let tokens = {
                    let slot = state.generation.as_mut()?;
                    let tokens = self.settle_check(slot, &settle)?;
                    let unusable = settle
                        .response
                        .as_object()
                        .is_some_and(|object| object.contains_key("unusable_response"));
                    if !unusable
                        && settle
                            .response
                            .as_object()
                            .and_then(|o| o.get("ideas"))
                            .is_none_or(|ideas| {
                                !ideas.as_array().is_some_and(|ideas| {
                                    !ideas.is_empty()
                                        && ideas.len() <= (self.request.n_ideas as usize) * 2
                                })
                            })
                    {
                        return None;
                    }
                    slot.settlement = Some(SettledCall {
                        model: settle.model.clone(),
                        response: settle.response.clone(),
                        usage: settle.usage.clone(),
                    });
                    tokens
                };
                let consumed = state.consumed_tokens.checked_add(tokens)?;
                state.consumed_tokens = consumed;
                let slot_ref = state.generation.as_ref().expect("generation settled");
                let row = state.journal_row(slot_ref, "settled", tokens, consumed);
                Some((state, Some(row), None))
            }
            Transition::ReserveJudge(reserve) => {
                let generation = state.generation.as_ref()?;
                generation.settlement.as_ref()?;
                let slot_index = reserve.slot as usize;
                if slot_index == 0 || slot_index > self.request.n_ideas as usize {
                    return None;
                }
                if state.judges.len() >= slot_index {
                    let pending = &state.judges[slot_index - 1];
                    if pending.settlement.is_none()
                        && pending.request_digest == reserve.call.request_digest
                        && pending.nonce == reserve.call.nonce
                        && pending.reserved_tokens == reserve.call.reserved_tokens
                    {
                        return Some((state, None, None));
                    }
                    return None;
                }
                if state.judges.len() + 1 != slot_index {
                    return None;
                }
                if state
                    .judges
                    .last()
                    .is_some_and(|judge| judge.settlement.is_none())
                {
                    return None;
                }
                self.reserve_check(&state, &reserve.call)?;
                let slot = CallSlot {
                    attempt_ordinal: state.base_ordinal.checked_add(1 + slot_index as u64)?,
                    request_digest: reserve.call.request_digest,
                    nonce: reserve.call.nonce,
                    reserved_tokens: reserve.call.reserved_tokens,
                    settlement: None,
                };
                let row = state.journal_row(&slot, "dispatch_intent", 0, state.consumed_tokens);
                state.judges.push(slot);
                Some((state, Some(row), None))
            }
            Transition::SettleJudge(settle) => {
                let slot_index = settle.slot as usize;
                if slot_index == 0 || slot_index > state.judges.len() {
                    return None;
                }
                let already = state.judges[slot_index - 1]
                    .settlement
                    .as_ref()
                    .map(|existing| {
                        existing.model == settle.settle.model
                            && existing.response == settle.settle.response
                            && existing.usage == settle.settle.usage
                    })
                    .unwrap_or(false);
                if state.judges[slot_index - 1].settlement.is_some() {
                    return already.then(|| (state.clone(), None, None));
                }
                if !Self::judge_response_ok(&settle.settle.response) {
                    return None;
                }
                let tokens = {
                    let slot = &mut state.judges[slot_index - 1];
                    let tokens = self.settle_check(slot, &settle.settle)?;
                    slot.settlement = Some(SettledCall {
                        model: settle.settle.model.clone(),
                        response: settle.settle.response.clone(),
                        usage: settle.settle.usage.clone(),
                    });
                    tokens
                };
                let consumed = state.consumed_tokens.checked_add(tokens)?;
                state.consumed_tokens = consumed;
                let slot_ref = &state.judges[slot_index - 1];
                let row = state.journal_row(slot_ref, "settled", tokens, consumed);
                Some((state, Some(row), None))
            }
            Transition::Finalize(finalize) => {
                let data = self.finalize_data(&state, &finalize.ideate_artifact)?;
                state.finalized = true;
                Some((state, None, Some(data)))
            }
        }
    }

    fn finalize_data(&self, state: &IdeateState, artifact: &Value) -> Option<FinalizeData> {
        let generation = state.generation.as_ref()?;
        generation.settlement.as_ref()?;
        if state.judges.iter().any(|judge| judge.settlement.is_none()) {
            return None;
        }
        let (candidate, _mapped) = self.survey_candidate.as_ref()?;
        let survey_md = candidate["survey_md"]
            .as_str()
            .filter(|text| !text.trim().is_empty())?;
        let gap_map = candidate["gap_map"].as_object()?;
        let open_gap_rows = gap_map.get("open_gaps")?.as_array()?;
        let gap_ids: Vec<&str> = open_gap_rows
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect();

        let accepted = artifact["accepted"].as_array()?;
        let rejected = artifact["rejected"].as_array()?;
        let judged = state.judges.len();
        if judged > accepted.len() + rejected.len() || judged > self.request.n_ideas as usize {
            return None;
        }
        // Zero-judge finalize is only the structural-rejection terminal:
        // every generated candidate was refused before judging.
        if judged == 0 && !accepted.is_empty() {
            return None;
        }
        let ideate_tokens = state.consumed_tokens.checked_sub(state.base_tokens)?;
        if artifact["usage"]["total_tokens"].as_u64() != Some(ideate_tokens) {
            return None;
        }
        let gate = artifact["gate_reached"].as_str()?;
        if !matches!(gate, "accepted" | "structural" | "rubric" | "none") {
            return None;
        }
        artifact["threshold"].as_f64()?;
        for idea in accepted.iter() {
            let linked = idea["linked_gap_id"].as_str().unwrap_or("");
            if !gap_ids.contains(&linked) {
                return None;
            }
            let scores = idea["scores"].as_object()?;
            if !["novelty", "falsifiability", "mechanism_depth", "value"]
                .iter()
                .all(|axis| {
                    scores
                        .get(*axis)
                        .and_then(Value::as_i64)
                        .is_some_and(|score| (1..=5).contains(&score))
                })
            {
                return None;
            }
        }

        let survey_stage = json!({
            "ok":true,
            "checkpoint_version":"comparison-matrix-v2",
            "checkpoint_contract":SURVEY_CONTRACT,
            "artifact":{
                "survey_md":survey_md,
                "open_gaps":Value::Object(gap_map.clone()),
                "usage":{"total_tokens":state.base_tokens}
            }
        });
        let mut artifact = artifact.clone();
        if let Some(object) = artifact.as_object_mut() {
            object
                .entry("direction".to_string())
                .or_insert_with(|| Value::String(self.request.direction.clone()));
            object
                .entry("lang".to_string())
                .or_insert_with(|| Value::String(self.request.lang.clone()));
        }
        let ideate_stage = json!({
            "ok":true,
            "checkpoint_version":"causal-mechanism-v2",
            "checkpoint_contract":IDEATE_CONTRACT,
            "artifact":artifact
        });
        let previous_attempt_ordinal = state.base_ordinal.checked_add(1 + judged as u64)?;
        let evaluation_plan = json!({
            "model":self.request.model,
            "primary_judges":self.request.primary_judges,
            "budget_binding_digest":self.binding,
            "previous_attempt_ordinal":previous_attempt_ordinal
        });
        Some(FinalizeData {
            survey_stage,
            ideate_stage,
            evaluation_plan,
        })
    }
}

/// Apply a verified finalize outcome to the run record (storage side).
pub fn apply_finalize(
    run: &mut Value,
    task: &str,
    state: &IdeateState,
    data: &FinalizeData,
    now_ms: u64,
) -> bool {
    let Some(checkpoint) = run["checkpoint"].as_object_mut() else {
        return false;
    };
    let Some(stages) = checkpoint["stages"].as_object_mut() else {
        return false;
    };
    stages.insert("survey".to_string(), data.survey_stage.clone());
    stages.insert("ideate".to_string(), data.ideate_stage.clone());
    checkpoint.insert(
        "evaluation_plan_v1".to_string(),
        data.evaluation_plan.clone(),
    );
    checkpoint.insert(
        STATE.to_string(),
        serde_json::to_value(state).unwrap_or(Value::Null),
    );
    run["updated_at"] = json!(now_ms);
    run["research_progress"] = json!({
        "schema_version":1,"run_id":task,"stage":"ideate","activity":"stage_done"
    });
    true
}

pub fn record_progress(run: &mut Value, task: &str, settled: bool, now_ms: u64) {
    run["updated_at"] = json!(now_ms);
    run["research_progress"] = json!({
        "schema_version":1,"run_id":task,"stage":"ideate",
        "activity":if settled {"response_recorded"} else {"dispatch_intent"}
    });
}

pub fn retained_state(run: &Value) -> Option<IdeateState> {
    serde_json::from_value(run["checkpoint"][STATE].clone()).ok()
}

#[derive(Clone, Debug, PartialEq)]
pub struct IdeateSnapshot {
    pub finalized: bool,
    pub generation_pending: bool,
    pub generation_response: Option<Value>,
    pub settled_judges: usize,
    pub pending_judge: Option<u8>,
    pub producer_id: Option<String>,
    pub consumed_tokens: u64,
    pub base_tokens: u64,
}

pub fn snapshot(run: &Value) -> IdeateSnapshot {
    let Some(state) = retained_state(run) else {
        return IdeateSnapshot {
            finalized: false,
            generation_pending: false,
            generation_response: None,
            settled_judges: 0,
            pending_judge: None,
            producer_id: None,
            consumed_tokens: 0,
            base_tokens: 0,
        };
    };
    let pending_judge = state
        .judges
        .iter()
        .enumerate()
        .find(|(_, judge)| judge.settlement.is_none())
        .map(|(index, _)| (index + 1) as u8);
    IdeateSnapshot {
        finalized: state.finalized,
        generation_pending: state
            .generation
            .as_ref()
            .is_some_and(|slot| slot.settlement.is_none()),
        generation_response: state
            .generation
            .and_then(|slot| slot.settlement)
            .map(|settled| settled.response),
        settled_judges: state
            .judges
            .iter()
            .filter(|judge| judge.settlement.is_some())
            .count(),
        pending_judge,
        producer_id: Some(state.producer_id),
        consumed_tokens: state.consumed_tokens,
        base_tokens: state.base_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research_discovery::PublicationEvidence;
    use sha2::{Digest, Sha256};

    fn hash(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn journal_row(
        prefix: &str,
        ordinal: u64,
        phase: &str,
        producer: &str,
        task_id: &str,
        reserved: u64,
        reported: u64,
        observed: u64,
        binding: &str,
    ) -> Value {
        json!({
            "version":1,
            "key":format!("{prefix}{ordinal:020}-{}", if phase=="dispatch_intent" {"dispatch_intent"} else {"terminal"}),
            "value":{
                "schema_version":1,"binding_sha256":binding,"producer_id":producer,
                "attempt_ordinal":ordinal,"attempt_task_id":task_id,"phase":phase,
                "usage_complete":phase=="settled","reserved_tokens":reserved,
                "reported_tokens":reported,"account_observed_tokens":observed
            }
        })
    }

    fn usage(total: u64) -> Value {
        json!({"total_tokens":total,"prompt_tokens":total-1,"completion_tokens":1,"calls":1})
    }

    #[test]
    fn full_lifecycle_continues_survey_journal_and_finalizes() {
        let owner = 7u64;
        let producer = "3".repeat(32);
        let request = BirthRequest {
            direction: "Fixture direction".into(),
            lang: "en".into(),
            n_ideas: 3,
            seed_arxiv_ids: vec![
                "2401.00001".into(),
                "2401.00002".into(),
                "2401.00003".into(),
            ],
            conversation_id: "conversation".into(),
            source_tool: "0".repeat(64),
            model: "fixture-model".into(),
            primary_judges: 2,
            discovery: None,
        };
        let task = birth::task_id(&request);
        let rows = json!(request
            .seed_arxiv_ids
            .iter()
            .map(|id| json!({
                "arxivId":id,"id":format!("paper-{id}"),"paperHash":format!("hash-{id}"),
                "parsedTextSha256":"a".repeat(64),"parsedTextLength":1000,
                "parserVersion":"native_pdf_parser","updatedAt":123
            }))
            .collect::<Vec<_>>());
        let inputs = birth::inputs(&request.seed_arxiv_ids, &rows).unwrap();
        let (mut run, budget) = birth::record(owner, &request, inputs, 1_700_000_000_000, hash);
        assert!(birth::finish_harvest(
            &mut run,
            &request,
            &rows,
            1_700_000_000_100
        ));
        let binding = run["checkpoint"][PLAN]["budget_binding_digest"]
            .as_str()
            .unwrap()
            .to_owned();

        let map_intent = json!({
            "request_sha256":"1".repeat(64),"evidence_sha256":"2".repeat(64),
            "paper_ids":request.seed_arxiv_ids,"nonce":producer,"reserved_tokens":4000
        });
        let map_summary = json!({
            "summary":{"paper_ids":request.seed_arxiv_ids,"summary":"s","support":"s","counterevidence":"c"},
            "matrix":[]
        });
        let map_settlement = json!({
            "request_sha256":"1".repeat(64),"nonce":producer,"model":"fixture-model",
            "usage":usage(178),"response":{"map_summary":map_summary}
        });
        run["checkpoint"]["survey_map_v1"] =
            json!({"intent":map_intent,"settlement":map_settlement});
        let synth_intent = json!({
            "request_sha256":"4".repeat(64),"evidence_sha256":"6".repeat(64),
            "paper_ids":request.seed_arxiv_ids,"nonce":"5".repeat(32),"reserved_tokens":4000
        });
        let synthesis = json!({
            "survey_md":"Survey text",
            "gap_map":{"open_gaps":[{"id":"gap-1","gap":"Open problem","why_open":"w","evidence":["2401.00001"]}]}
        });
        let synth_settlement = json!({
            "request_sha256":"4".repeat(64),"nonce":"5".repeat(32),"model":"fixture-model",
            "usage":usage(322),"response":{"synthesis":synthesis}
        });
        run["checkpoint"]["survey_synthesis_v1"] =
            json!({"intent":synth_intent,"settlement":synth_settlement});

        let prefix = format!("{owner}:{}-", hash(task.as_bytes()));
        let mut rows_journal = vec![
            journal_row(
                &prefix,
                1,
                "dispatch_intent",
                &producer,
                "research-survey-map:a",
                4000,
                0,
                0,
                &binding,
            ),
            journal_row(
                &prefix,
                1,
                "settled",
                &producer,
                "research-survey-map:a",
                4000,
                178,
                178,
                &binding,
            ),
            journal_row(
                &prefix,
                2,
                "dispatch_intent",
                &producer,
                "research-survey-synthesis:b",
                4000,
                0,
                178,
                &binding,
            ),
            journal_row(
                &prefix,
                2,
                "settled",
                &producer,
                "research-survey-synthesis:b",
                4000,
                322,
                500,
                &binding,
            ),
        ];

        let reload = |run: &Value, rows: &[Value]| -> IdeateLedger {
            let mut ledger = IdeateLedger::load(owner, &task, run, &budget, hash).unwrap();
            for row in rows {
                ledger.observe(row).unwrap();
            }
            ledger
        };
        let store = |run: &mut Value, state: &IdeateState| {
            run["checkpoint"][STATE] = serde_json::to_value(state).unwrap();
        };

        let (state, write, _) = reload(&run, &rows_journal)
            .transition(
                DispatchCommand {
                    version: 2,
                    producer_id: producer.clone(),
                    transition: Transition::ReserveGenerate(ReserveCall {
                        request_digest: "a".repeat(64),
                        nonce: "b".repeat(32),
                        reserved_tokens: 9000,
                    }),
                },
                0,
            )
            .unwrap();
        let write = write.unwrap();
        assert_eq!(write.ordinal, 3);
        assert_eq!(write.value["producer_id"], producer);
        rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
        store(&mut run, &state);

        let generation_response = json!({"ideas":[
            {"title":"Candidate one","linked_gap_id":"gap-1"},
            {"title":"Candidate two","linked_gap_id":"gap-1"}
        ]});
        let (state, write, _) = reload(&run, &rows_journal)
            .transition(
                DispatchCommand {
                    version: 3,
                    producer_id: producer.clone(),
                    transition: Transition::SettleGenerate(SettleCall {
                        request_digest: "a".repeat(64),
                        nonce: "b".repeat(32),
                        attempt_ordinal: 3,
                        model: "fixture-model".into(),
                        response: generation_response,
                        usage: usage(1000),
                    }),
                },
                0,
            )
            .unwrap();
        let write = write.unwrap();
        rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
        store(&mut run, &state);

        let judge_response = json!({
            "mechanism_delta":"mechanism-level","closest_neighbor":"2401.00001",
            "scores":{"novelty":4,"falsifiability":4,"mechanism_depth":4,"value":4},
            "justifications":{},"verdict":"novel","prior_set":{"retrieved_ids":["2401.00001"]}
        });
        for (slot, ordinal, response, tokens) in [
            (1u8, 4u64, judge_response.clone(), 200u64),
            (2u8, 5u64, json!({"unusable_response":"not json"}), 150u64),
        ] {
            let (state, write, _) = reload(&run, &rows_journal)
                .transition(
                    DispatchCommand {
                        version: 4,
                        producer_id: producer.clone(),
                        transition: Transition::ReserveJudge(ReserveJudgeCall {
                            slot,
                            call: ReserveCall {
                                request_digest: format!("{slot}").repeat(64),
                                nonce: "c".repeat(32),
                                reserved_tokens: 2000,
                            },
                        }),
                    },
                    0,
                )
                .unwrap();
            let write = write.unwrap();
            assert_eq!(write.ordinal, ordinal);
            rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
            store(&mut run, &state);
            let (state, write, _) = reload(&run, &rows_journal)
                .transition(
                    DispatchCommand {
                        version: 5,
                        producer_id: producer.clone(),
                        transition: Transition::SettleJudge(SettleJudgeCall {
                            slot,
                            settle: SettleCall {
                                request_digest: format!("{slot}").repeat(64),
                                nonce: "c".repeat(32),
                                attempt_ordinal: ordinal,
                                model: "fixture-model".into(),
                                response,
                                usage: usage(tokens),
                            },
                        }),
                    },
                    0,
                )
                .unwrap();
            let write = write.unwrap();
            rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
            store(&mut run, &state);
        }

        let artifact = json!({
            "accepted":[{
                "title":"Candidate one","linked_gap_id":"gap-1",
                "scores":{"novelty":4,"falsifiability":4,"mechanism_depth":4,"value":4},
                "overall":4.0
            }],
            "rejected":[{"title":"Candidate two","reject_stage":"rubric"}],
            "threshold":4.0,"gate_reached":"accepted",
            "usage":{"prompt_tokens":1347,"completion_tokens":3,"total_tokens":1350,"calls":3}
        });
        let (state, write, finalize) = reload(&run, &rows_journal)
            .transition(
                DispatchCommand {
                    version: 6,
                    producer_id: producer.clone(),
                    transition: Transition::Finalize(FinalizeCall {
                        ideate_artifact: artifact,
                    }),
                },
                0,
            )
            .unwrap();
        assert!(write.is_none());
        let finalize = finalize.unwrap();
        assert_eq!(
            finalize.survey_stage["artifact"]["usage"]["total_tokens"],
            500
        );
        assert_eq!(
            finalize.survey_stage["artifact"]["survey_md"],
            "Survey text"
        );
        assert_eq!(finalize.evaluation_plan["previous_attempt_ordinal"], 5);
        assert!(apply_finalize(
            &mut run,
            &task,
            &state,
            &finalize,
            1_700_000_000_200
        ));

        let evidence =
            PublicationEvidence::from_ideation(&run, 1850, hash).expect("ideation evidence");
        assert_eq!(evidence.total_tokens, 1850);
    }
}
