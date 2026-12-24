//! Paid Survey phases after a verified cached harvest. Both authorities use
//! the existing physical model journal and commit the response with its charge.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::research_discovery_birth::{self as birth, BirthRequest, PLAN};
use crate::research_review_dispatch::JournalWrite;

pub const PROTOCOL: &str = "research-survey-map/v1";
pub const JOB_KIND: &str = "research-survey-map";
pub const STATE: &str = "survey_map_v1";
pub const SYNTHESIS_JOB: &str = "research-survey-synthesis";
pub const SYNTHESIS_STATE: &str = "survey_synthesis_v1";
pub const MULTI_SYNTHESIS_JOB: &str = "research-survey-multi-synthesis";
pub const MULTI_SYNTHESIS_STATE: &str = "survey_multi_synthesis_v1";
pub const MAP_BATCH_JOB: &str = "research-survey-map-batch";
const MAP_BATCHES: &str = "survey_map_batches_v1";
pub const REDUCE_JOB: &str = "research-survey-reduce";
pub const REDUCE_STATE: &str = "survey_reduce_v1";
pub const REDUCE_GROUP_JOB: &str = "research-survey-reduce-group";
const REDUCE_GROUPS: &str = "survey_reduce_groups_v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Map,
    MapBatch(u64),
    Reduce(u64),
    ReduceGroup { ordinal: u64, group: u64 },
    Synthesis,
    MultiSynthesis(u64),
}

impl Phase {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Map => JOB_KIND,
            Self::MapBatch(_) => MAP_BATCH_JOB,
            Self::Reduce(_) => REDUCE_JOB,
            Self::ReduceGroup { .. } => REDUCE_GROUP_JOB,
            Self::Synthesis => SYNTHESIS_JOB,
            Self::MultiSynthesis(_) => MULTI_SYNTHESIS_JOB,
        }
    }

    pub fn job_id(self, owner: u64, task: &str) -> String {
        match self {
            Self::MapBatch(ordinal) => format!("{}:{owner}:{task}:{ordinal}", self.kind()),
            Self::ReduceGroup { group, .. } => format!("{}:{owner}:{task}:{group}", self.kind()),
            _ => format!("{}:{owner}:{task}", self.kind()),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Map | Self::MapBatch(_) => "map",
            Self::Reduce(_) | Self::ReduceGroup { .. } => "reduce",
            Self::Synthesis | Self::MultiSynthesis(_) => "synthesis",
        }
    }

    pub fn retained(self, run: &Value) -> &Value {
        let checkpoint = &run["checkpoint"];
        match self {
            Self::Map => &checkpoint[STATE],
            Self::MapBatch(ordinal) => ordinal
                .checked_sub(2)
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| checkpoint[MAP_BATCHES].get(index))
                .unwrap_or(&Value::Null),
            Self::Reduce(_) => &checkpoint[REDUCE_STATE],
            Self::ReduceGroup { group, .. } => reduce_group_index(group)
                .and_then(|index| checkpoint[REDUCE_GROUPS].get(index))
                .unwrap_or(&Value::Null),
            Self::Synthesis => &checkpoint[SYNTHESIS_STATE],
            Self::MultiSynthesis(_) => &checkpoint[MULTI_SYNTHESIS_STATE],
        }
    }

    pub fn write_state(self, run: &mut Value, state: State) -> Option<()> {
        let checkpoint = &mut run["checkpoint"];
        match self {
            Self::Map => checkpoint[STATE] = json!(state),
            Self::Reduce(_) => checkpoint[REDUCE_STATE] = json!(state),
            Self::Synthesis => checkpoint[SYNTHESIS_STATE] = json!(state),
            Self::MultiSynthesis(_) => checkpoint[MULTI_SYNTHESIS_STATE] = json!(state),
            Self::MapBatch(ordinal) => write_indexed_state(
                &mut checkpoint[MAP_BATCHES],
                usize::try_from(ordinal.checked_sub(2)?).ok()?,
                state,
            )?,
            Self::ReduceGroup { group, .. } => write_indexed_state(
                &mut checkpoint[REDUCE_GROUPS],
                reduce_group_index(group)?,
                state,
            )?,
        }
        Some(())
    }

    pub fn response_key(self) -> &'static str {
        match self {
            Self::Map | Self::MapBatch(_) => "map_summary",
            Self::Reduce(_) | Self::ReduceGroup { .. } => "reduce_summary",
            Self::Synthesis | Self::MultiSynthesis(_) => "synthesis",
        }
    }

    pub fn ordinal(self) -> u64 {
        match self {
            Self::Map => 1,
            Self::MapBatch(ordinal) | Self::Reduce(ordinal) | Self::ReduceGroup { ordinal, .. } => {
                ordinal
            }
            Self::Synthesis => 2,
            Self::MultiSynthesis(ordinal) => ordinal,
        }
    }
}

fn reduce_group_index(group: u64) -> Option<usize> {
    usize::try_from(group.checked_sub(2)?).ok()
}

fn write_indexed_state(states: &mut Value, index: usize, state: State) -> Option<()> {
    if states.is_null() {
        *states = json!([]);
    }
    let states = states.as_array_mut()?;
    if index == states.len() {
        states.push(json!(state));
    } else {
        *states.get_mut(index)? = json!(state);
    }
    Some(())
}

pub fn reduction_phase(map_count: u64, group: u64) -> Phase {
    let ordinal = map_count + group;
    if group == 1 {
        Phase::Reduce(ordinal)
    } else {
        Phase::ReduceGroup { ordinal, group }
    }
}

pub fn job_id(owner: u64, task: &str) -> String {
    Phase::Map.job_id(owner, task)
}

pub fn admission(task: &str, run: &Value) -> Option<BirthRequest> {
    let checkpoint = &run["checkpoint"];
    let plan = &checkpoint[PLAN];
    let harvest = &checkpoint["stages"]["harvest"];
    let request: BirthRequest = serde_json::from_value(plan["admission"].clone()).ok()?;
    (run["native_discovery"] == true
        && run["task_id"] == task
        && run["status"] == "interrupted"
        && birth::valid_request(&request)
        && birth::task_id(&request) == task
        && run["request"]["model"] == request.model
        && run["direction"] == request.direction
        && run["lang"] == request.lang
        && harvest["ok"] == true
        && harvest["artifact"]["usage"]["total_tokens"] == 0
        && harvest["artifact"]["inputs_sha256"] == plan["inputs_sha256"]
        && plan["inputs_sha256"]
            .as_str()
            .is_some_and(|digest| lower_hex(digest, 64))
        && ["survey", "ideate", "evaluate", "publish"]
            .iter()
            .all(|stage| checkpoint["stages"][*stage].is_null()))
    .then_some(request)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub version: u64,
    pub transition: Transition,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    Reserve(Intent),
    Settle(Settlement),
    ReserveSynthesis(Intent),
    SettleSynthesis(Settlement),
    ReserveMultiSynthesis {
        ordinal: u64,
        intent: Intent,
    },
    SettleMultiSynthesis {
        ordinal: u64,
        settlement: Settlement,
    },
    ReserveMapBatch {
        ordinal: u64,
        intent: Intent,
    },
    SettleMapBatch {
        ordinal: u64,
        settlement: Settlement,
    },
    ReserveReduce {
        ordinal: u64,
        intent: Intent,
    },
    SettleReduce {
        ordinal: u64,
        settlement: Settlement,
    },
    ReserveReduceGroup {
        ordinal: u64,
        group: u64,
        intent: Intent,
    },
    SettleReduceGroup {
        ordinal: u64,
        group: u64,
        settlement: Settlement,
    },
}

impl Transition {
    pub fn phase(&self) -> Phase {
        match self {
            Self::Reserve(_) | Self::Settle(_) => Phase::Map,
            Self::ReserveSynthesis(_) | Self::SettleSynthesis(_) => Phase::Synthesis,
            Self::ReserveMultiSynthesis { ordinal, .. }
            | Self::SettleMultiSynthesis { ordinal, .. } => Phase::MultiSynthesis(*ordinal),
            Self::ReserveReduce { ordinal, .. } | Self::SettleReduce { ordinal, .. } => {
                Phase::Reduce(*ordinal)
            }
            Self::ReserveReduceGroup { ordinal, group, .. }
            | Self::SettleReduceGroup { ordinal, group, .. } => Phase::ReduceGroup {
                ordinal: *ordinal,
                group: *group,
            },
            Self::ReserveMapBatch { ordinal, .. } | Self::SettleMapBatch { ordinal, .. } => {
                Phase::MapBatch(*ordinal)
            }
        }
    }

    pub fn is_settlement(&self) -> bool {
        matches!(
            self,
            Self::Settle(_)
                | Self::SettleSynthesis(_)
                | Self::SettleMultiSynthesis { .. }
                | Self::SettleMapBatch { .. }
                | Self::SettleReduce { .. }
                | Self::SettleReduceGroup { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub request_sha256: String,
    pub paper_ids: Vec<String>,
    pub evidence_sha256: String,
    pub nonce: String,
    pub reserved_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settlement {
    pub request_sha256: String,
    pub nonce: String,
    pub model: String,
    pub usage: Value,
    pub response: Value,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub intent: Intent,
    pub settlement: Option<Settlement>,
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn usage_tokens(settlement: &Settlement, request: &BirthRequest, intent: &Intent) -> Option<u64> {
    let usage = &settlement.usage;
    let tokens = usage["total_tokens"].as_u64()?;
    (settlement.model == request.model
        && settlement.request_sha256 == intent.request_sha256
        && settlement.nonce == intent.nonce
        && usage["prompt_tokens"]
            .as_u64()?
            .checked_add(usage["completion_tokens"].as_u64()?)
            == Some(tokens)
        && usage["calls"] == 1
        && (settlement.response.is_string() || settlement.response.is_object()))
    .then_some(tokens)
}

fn covered_map_prefix(request: &BirthRequest, state: &State, start: usize) -> Option<usize> {
    let receipt = state.settlement.as_ref()?;
    usage_tokens(receipt, request, &state.intent)?;
    let map = &receipt.response["map_summary"];
    let end = start.checked_add(state.intent.paper_ids.len())?;
    (!state.intent.paper_ids.is_empty()
        && request.seed_arxiv_ids.get(start..end)? == state.intent.paper_ids
        && map["summary"]["paper_ids"] == json!(state.intent.paper_ids)
        && ["summary", "support", "counterevidence"].iter().all(|key| {
            map["summary"][*key]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
        })
        && map["matrix"].is_array())
    .then_some(end)
}

fn retained_batches(run: &Value) -> Option<Vec<State>> {
    let value = &run["checkpoint"][MAP_BATCHES];
    if value.is_null() {
        Some(Vec::new())
    } else {
        serde_json::from_value(value.clone()).ok()
    }
}

/// A paid map job is selected from the exact retained ordered coverage, never
/// from a caller-provided index or an underspecified historical Survey result.
pub fn map_frontier(task: &str, run: &Value) -> Option<Phase> {
    let request = admission(task, run)?;
    let first: State = serde_json::from_value(Phase::Map.retained(run).clone()).ok()?;
    let mut covered = covered_map_prefix(&request, &first, 0)?;
    let batches = retained_batches(run)?;
    for (index, state) in batches.iter().enumerate() {
        let Some(end) = covered_map_prefix(&request, state, covered) else {
            return (index + 1 == batches.len()).then_some(Phase::MapBatch(index as u64 + 2));
        };
        covered = end;
    }
    if covered < request.seed_arxiv_ids.len() {
        Some(Phase::MapBatch(batches.len() as u64 + 2))
    } else if batches.is_empty() {
        None
    } else {
        Some(Phase::MapBatch(batches.len() as u64 + 1))
    }
}

/// The synthesis lane currently accepts the original complete single batch.
pub fn synthesis_input(task: &str, run: &Value) -> Option<Value> {
    let request = admission(task, run)?;
    let state: State = serde_json::from_value(Phase::Map.retained(run).clone()).ok()?;
    if !retained_batches(run)?.is_empty()
        || covered_map_prefix(&request, &state, 0)? != request.seed_arxiv_ids.len()
    {
        return None;
    }
    Some(state.settlement?.response["map_summary"].clone())
}

/// Read an acknowledged synthesis and the original mapped evidence scope.
pub fn retained_synthesis_candidate(task: &str, run: &Value) -> Option<(Value, Vec<String>)> {
    let request = admission(task, run)?;
    let single = Phase::Synthesis.retained(run);
    let multi = &run["checkpoint"][MULTI_SYNTHESIS_STATE];
    let stored = match (single.is_null(), multi.is_null()) {
        (false, true) => single,
        (true, false) => multi,
        _ => return None,
    };
    let state: State = serde_json::from_value(stored.clone()).ok()?;
    let settlement = state.settlement.as_ref()?;
    usage_tokens(settlement, &request, &state.intent)?;
    if state.intent.paper_ids != request.seed_arxiv_ids {
        return None;
    }
    let first: State = serde_json::from_value(Phase::Map.retained(run).clone()).ok()?;
    covered_map_prefix(&request, &first, 0)?;
    let result = settlement.response.get("synthesis")?;
    result
        .is_object()
        .then(|| (result.clone(), first.intent.paper_ids))
}

/// Ordered summaries available for the first group of a real reduction. Only a
/// complete prefix of acknowledged maps can contribute source material.
pub fn reduction_summaries(task: &str, run: &Value) -> Option<Vec<Value>> {
    let (_, maps) = complete_multi_map(task, run)?;
    Some(maps.into_iter().map(|map| map["summary"].clone()).collect())
}

fn complete_multi_map(task: &str, run: &Value) -> Option<(BirthRequest, Vec<Value>)> {
    let request = admission(task, run)?;
    let first: State = serde_json::from_value(Phase::Map.retained(run).clone()).ok()?;
    let batches = retained_batches(run)?;
    if batches.is_empty() || !Phase::Synthesis.retained(run).is_null() {
        return None;
    }
    let mut covered = 0;
    let mut maps = Vec::with_capacity(batches.len() + 1);
    for state in std::iter::once(first).chain(batches) {
        covered = covered_map_prefix(&request, &state, covered)?;
        maps.push(state.settlement?.response["map_summary"].clone());
    }
    (covered == request.seed_arxiv_ids.len()).then_some((request, maps))
}

pub struct MultiSynthesisInput {
    pub ordinal: u64,
    pub summaries: Vec<Value>,
    pub matrix: Vec<Value>,
    pub reduced_from: Option<Vec<Value>>,
}

impl MultiSynthesisInput {
    pub fn evidence_digest(&self, hash: impl Fn(&[u8]) -> String) -> String {
        hash(&birth::sorted_bytes(
            json!({"summaries":self.summaries,"matrix":self.matrix}),
        ))
    }
}

pub fn multi_synthesis_input(
    task: &str,
    run: &Value,
    hash: impl Fn(&[u8]) -> String,
) -> Option<MultiSynthesisInput> {
    let (request, maps) = complete_multi_map(task, run)?;
    let matrix = maps
        .iter()
        .flat_map(|map| map["matrix"].as_array().into_iter().flatten())
        .cloned()
        .collect();
    let mapped: Vec<Value> = maps.into_iter().map(|map| map["summary"].clone()).collect();
    let mut ordinal = mapped.len() as u64 + 1;
    let first: Option<State> =
        serde_json::from_value(run["checkpoint"][REDUCE_STATE].clone()).ok()?;
    let groups = retained_reduce_groups(run)?;
    let (summaries, reduced_from) = match first {
        None if groups.is_empty() => (mapped, None),
        None => return None,
        Some(first) => {
            let witness = ReductionWitness::from_summaries(&mapped, &hash);
            let mut end = 0;
            let mut reduced = Vec::with_capacity(groups.len() + 1);
            for state in std::iter::once(first).chain(groups) {
                end = witness.group_end(&request, end, &state.intent)?;
                let result = reduced_summary(&request, &state)?;
                reduced.push(result.clone());
            }
            if end != request.seed_arxiv_ids.len() {
                return None;
            }
            ordinal += reduced.len() as u64;
            (reduced, Some(mapped))
        }
    };
    Some(MultiSynthesisInput {
        ordinal,
        summaries,
        matrix,
        reduced_from,
    })
}

fn retained_reduce_groups(run: &Value) -> Option<Vec<State>> {
    match &run["checkpoint"][REDUCE_GROUPS] {
        Value::Null => Some(Vec::new()),
        states => serde_json::from_value(states.clone()).ok(),
    }
}

fn reduced_summary<'a>(request: &BirthRequest, state: &'a State) -> Option<&'a Value> {
    let settlement = state.settlement.as_ref()?;
    usage_tokens(settlement, request, &state.intent)?;
    let result = &settlement.response["reduce_summary"];
    (result["paper_ids"] == json!(state.intent.paper_ids)
        && ["summary", "support", "counterevidence"]
            .iter()
            .all(|field| {
                result[*field]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            }))
    .then_some(result)
}

struct ReductionWitness {
    digest: String,
    group_end_candidates: Vec<usize>,
}

impl ReductionWitness {
    fn from_summaries(summaries: &[Value], hash: impl Fn(&[u8]) -> String) -> Self {
        let mut end = 0;
        let group_end_candidates = summaries
            .iter()
            .filter_map(|summary| {
                end += summary["paper_ids"].as_array()?.len();
                Some(end)
            })
            .collect();
        Self {
            digest: hash(&birth::sorted_bytes(json!(summaries))),
            group_end_candidates,
        }
    }
    fn group_end(&self, request: &BirthRequest, start: usize, intent: &Intent) -> Option<usize> {
        let end = start.checked_add(intent.paper_ids.len())?;
        (!intent.paper_ids.is_empty()
            && self.digest == intent.evidence_sha256
            && self.group_end_candidates.contains(&end)
            && request.seed_arxiv_ids.get(start..end)? == intent.paper_ids)
            .then_some(end)
    }
}

pub struct MapLedger {
    binding: String,
    request: BirthRequest,
    retained_map: Option<State>,
    retained_batches: Vec<State>,
    retained_synthesis: Option<State>,
    retained_multi_synthesis: Option<State>,
    multi_synthesis_witness: Option<(u64, String)>,
    retained_reduce: Option<State>,
    retained_reduce_groups: Vec<State>,
    reduction_witness: Option<ReductionWitness>,
    synthesis_input_hash: Option<String>,
    observed: usize,
    observed_charge: u64,
    max_tokens: Option<u64>,
    deadline: Option<f64>,
}

impl MapLedger {
    pub fn load(
        owner: u64,
        task: &str,
        run: &Value,
        budget: &Value,
        hash: impl Fn(&[u8]) -> String,
    ) -> Option<Self> {
        let request = admission(task, run)?;
        let plan = &run["checkpoint"][PLAN];
        let hash_inputs = hash(&birth::sorted_bytes(plan["inputs"].clone()));
        let binding = hash(&birth::sorted_bytes(budget.clone()));
        let identity = json!({
            "created_at":run["created_at"],"direction":run["direction"],"lang":run["lang"],
            "request":run["request"],"task_id":task
        });
        if budget["schema_version"] != 1
            || budget["owner_user_id"] != owner
            || budget["task_id"] != task
            || budget["source_identity_sha256"] != hash(&birth::sorted_bytes(identity))
            || plan["inputs_sha256"] != hash_inputs
            || plan["budget_binding_digest"] != binding
        {
            return None;
        }
        let limits = budget["execution_limits"].as_object()?;
        if limits.len() != 3 || !limits.get("max_tool_calls")?.is_null() {
            return None;
        }
        let max_tokens = limits.get("max_tokens")?;
        let deadline = limits.get("deadline")?;
        Some(Self {
            binding,
            request,
            retained_map: serde_json::from_value(run["checkpoint"][STATE].clone()).ok()?,
            retained_batches: retained_batches(run)?,
            retained_synthesis: serde_json::from_value(run["checkpoint"][SYNTHESIS_STATE].clone())
                .ok()?,
            retained_reduce: serde_json::from_value(run["checkpoint"][REDUCE_STATE].clone())
                .ok()?,
            retained_reduce_groups: retained_reduce_groups(run)?,
            retained_multi_synthesis: serde_json::from_value(
                run["checkpoint"][MULTI_SYNTHESIS_STATE].clone(),
            )
            .ok()?,
            multi_synthesis_witness: multi_synthesis_input(task, run, &hash)
                .map(|input| (input.ordinal, input.evidence_digest(&hash))),
            reduction_witness: reduction_summaries(task, run)
                .map(|summaries| ReductionWitness::from_summaries(&summaries, &hash)),
            synthesis_input_hash: synthesis_input(task, run)
                .map(|input| hash(&birth::sorted_bytes(input))),
            observed: 0,
            observed_charge: 0,
            max_tokens: if max_tokens.is_null() {
                None
            } else {
                Some(max_tokens.as_u64()?)
            },
            deadline: if deadline.is_null() {
                None
            } else {
                Some(deadline.as_f64().filter(|v| v.is_finite() && *v >= 0.0)?)
            },
        })
    }

    fn row(
        &self,
        phase: Phase,
        intent: &Intent,
        settlement: Option<&Settlement>,
    ) -> Option<JournalWrite> {
        let tokens = match settlement {
            Some(settlement) => usage_tokens(settlement, &self.request, intent)?,
            None => 0,
        };
        let producer = match phase {
            Phase::Map => &intent.nonce,
            _ => &self.retained_map.as_ref()?.intent.nonce,
        };
        let account_observed = self.observed_charge.checked_add(tokens)?;
        let settled = settlement.is_some();
        Some(JournalWrite {
            ordinal: phase.ordinal(),
            key_phase: if settled {
                "terminal"
            } else {
                "dispatch_intent"
            },
            value: json!({"schema_version":1,"binding_sha256":self.binding,
                "producer_id":producer,"attempt_ordinal":phase.ordinal(),
                "attempt_task_id":format!("{}:{}", phase.kind(), intent.request_sha256),
                "phase":if settled {"settled"} else {"dispatch_intent"}, "usage_complete":settled,
                "reserved_tokens":intent.reserved_tokens,"reported_tokens":tokens,"account_observed_tokens":account_observed}),
        })
    }

    fn reduction_coverage_before(&self, group: u64) -> Option<usize> {
        let witness = self.reduction_witness.as_ref()?;
        let mut end = 0;
        for prior in 1..group {
            let state = if prior == 1 {
                self.retained_reduce.as_ref()?
            } else {
                self.retained_reduce_groups
                    .get(reduce_group_index(prior)?)?
            };
            reduced_summary(&self.request, state)?;
            end = witness.group_end(&self.request, end, &state.intent)?;
        }
        Some(end)
    }

    pub fn observe(&mut self, prefix: &str, value: &Value) -> Option<()> {
        let ordinal = self.observed / 2;
        let terminal = self.observed % 2 == 1;
        let (phase, retained) = if ordinal == 0 {
            (Phase::Map, self.retained_map.as_ref()?)
        } else if ordinal == 1 && self.retained_synthesis.is_some() {
            (Phase::Synthesis, self.retained_synthesis.as_ref()?)
        } else if self.retained_multi_synthesis.is_some()
            && ordinal as u64 + 1 == self.multi_synthesis_witness.as_ref()?.0
        {
            let retained = self.retained_multi_synthesis.as_ref()?;
            if retained.intent.evidence_sha256 != self.multi_synthesis_witness.as_ref()?.1
                || retained.intent.paper_ids != self.request.seed_arxiv_ids
            {
                return None;
            }
            (Phase::MultiSynthesis(ordinal as u64 + 1), retained)
        } else if ordinal > self.retained_batches.len() {
            let maps = self.retained_batches.len() as u64 + 1;
            let group = ordinal as u64 + 1 - maps;
            let state = if group == 1 {
                self.retained_reduce.as_ref()?
            } else {
                self.retained_reduce_groups
                    .get(reduce_group_index(group)?)?
            };
            (reduction_phase(maps, group), state)
        } else {
            (
                Phase::MapBatch(ordinal as u64 + 1),
                self.retained_batches.get(ordinal - 1)?,
            )
        };
        if phase == Phase::Synthesis
            && (Some(&retained.intent.evidence_sha256) != self.synthesis_input_hash.as_ref()
                || retained.intent.paper_ids != self.request.seed_arxiv_ids)
        {
            return None;
        }
        let reduce_group = match phase {
            Phase::Reduce(_) => Some(1),
            Phase::ReduceGroup { group, .. } => Some(group),
            _ => None,
        };
        if let Some(group) = reduce_group {
            let start = self.reduction_coverage_before(group)?;
            self.reduction_witness
                .as_ref()?
                .group_end(&self.request, start, &retained.intent)?;
        }
        let settlement = if terminal {
            Some(retained.settlement.as_ref()?)
        } else {
            None
        };
        let expected = self.row(phase, &retained.intent, settlement)?;
        if value["version"] != 1
            || value["key"] != expected.key(prefix)
            || value["value"] != expected.value
        {
            return None;
        }
        self.observed += 1;
        self.observed_charge = expected.value["account_observed_tokens"].as_u64()?;
        Some(())
    }

    pub fn transition(
        mut self,
        event: Transition,
        now_ms: u64,
    ) -> Option<(State, Option<JournalWrite>)> {
        let rows = |state: &State| 1 + usize::from(state.settlement.is_some());
        let expected_rows = self.retained_map.as_ref().map_or(0, rows)
            + self.retained_synthesis.as_ref().map_or(0, rows)
            + self.retained_multi_synthesis.as_ref().map_or(0, rows)
            + self.retained_reduce.as_ref().map_or(0, rows)
            + self.retained_reduce_groups.iter().map(rows).sum::<usize>()
            + self.retained_batches.iter().map(rows).sum::<usize>();
        if self.observed != expected_rows {
            return None;
        }
        let phase = event.phase();
        if self.retained_multi_synthesis.is_some() && !matches!(phase, Phase::MultiSynthesis(_)) {
            return None;
        }
        let mut covered = None;
        let mut reduced = None;
        let retained = match phase {
            Phase::Map
                if self.retained_synthesis.is_none()
                    && self.retained_reduce.is_none()
                    && self.retained_batches.is_empty() =>
            {
                self.retained_map.take()
            }
            Phase::Synthesis
                if self.retained_batches.is_empty() && self.retained_reduce.is_none() =>
            {
                self.synthesis_input_hash.as_ref()?;
                self.retained_synthesis.take()
            }
            Phase::MultiSynthesis(ordinal)
                if self.multi_synthesis_witness.as_ref()?.0 == ordinal =>
            {
                self.retained_multi_synthesis.take()
            }
            Phase::Reduce(ordinal)
                if ordinal == self.retained_batches.len() as u64 + 2
                    && self.retained_reduce_groups.is_empty() =>
            {
                reduced = Some(self.reduction_coverage_before(1)?);
                self.retained_reduce.take()
            }
            Phase::ReduceGroup { ordinal, group } => {
                let index = reduce_group_index(group)?;
                let map_count = self.retained_batches.len() as u64 + 1;
                let retained_count = self.retained_reduce_groups.len();
                if map_count.checked_add(group) != Some(ordinal)
                    || retained_count
                        .checked_sub(index)
                        .is_none_or(|remaining| remaining > 1)
                {
                    return None;
                }
                let start = self.reduction_coverage_before(group)?;
                if start >= self.request.seed_arxiv_ids.len() {
                    return None;
                }
                reduced = Some(start);
                if index < self.retained_reduce_groups.len() {
                    self.retained_reduce_groups.pop()
                } else {
                    None
                }
            }
            Phase::MapBatch(ordinal)
                if self.retained_synthesis.is_none() && self.retained_reduce.is_none() =>
            {
                let index = usize::try_from(ordinal.checked_sub(2)?).ok()?;
                let previous = self.retained_batches.get(..index)?;
                let first = self.retained_map.as_ref()?;
                let mut offset = covered_map_prefix(&self.request, first, 0)?;
                for batch in previous {
                    offset = covered_map_prefix(&self.request, batch, offset)?;
                }
                if offset >= self.request.seed_arxiv_ids.len()
                    || self.retained_batches.len() > index + 1
                {
                    return None;
                }
                covered = Some(offset);
                if index < self.retained_batches.len() {
                    self.retained_batches.pop()
                } else {
                    None
                }
            }
            _ => return None,
        };
        match event {
            Transition::Reserve(intent)
            | Transition::ReserveSynthesis(intent)
            | Transition::ReserveMultiSynthesis { intent, .. }
            | Transition::ReserveMapBatch { intent, .. }
            | Transition::ReserveReduce { intent, .. }
            | Transition::ReserveReduceGroup { intent, .. } => {
                if retained.is_some()
                    || (phase == Phase::Synthesis
                        && (Some(&intent.evidence_sha256) != self.synthesis_input_hash.as_ref()
                            || intent.paper_ids != self.request.seed_arxiv_ids))
                    || (matches!(phase, Phase::MultiSynthesis(_))
                        && (intent.evidence_sha256 != self.multi_synthesis_witness.as_ref()?.1
                            || intent.paper_ids != self.request.seed_arxiv_ids))
                    || reduced.is_some_and(|start| {
                        self.reduction_witness
                            .as_ref()
                            .and_then(|witness| witness.group_end(&self.request, start, &intent))
                            .is_none()
                    })
                    || covered.is_some_and(|start| {
                        self.request
                            .seed_arxiv_ids
                            .get(start..start.saturating_add(intent.paper_ids.len()))
                            != Some(intent.paper_ids.as_slice())
                    })
                    || !lower_hex(&intent.request_sha256, 64)
                    || !lower_hex(&intent.evidence_sha256, 64)
                    || intent.paper_ids.is_empty()
                    || !intent.paper_ids.iter().enumerate().all(|(index, paper)| {
                        self.request.seed_arxiv_ids.contains(paper)
                            && !intent.paper_ids[..index].contains(paper)
                    })
                    || !lower_hex(&intent.nonce, 32)
                    || intent.reserved_tokens == 0
                    || self.max_tokens.is_some_and(|budget| {
                        self.observed_charge
                            .checked_add(intent.reserved_tokens)
                            .is_none_or(|tokens| tokens > budget)
                    })
                    || self
                        .deadline
                        .is_some_and(|deadline| now_ms as f64 / 1000.0 >= deadline)
                {
                    return None;
                }
                let write = self.row(phase, &intent, None)?;
                Some((
                    State {
                        intent,
                        settlement: None,
                    },
                    Some(write),
                ))
            }
            Transition::Settle(settlement)
            | Transition::SettleSynthesis(settlement)
            | Transition::SettleMultiSynthesis { settlement, .. }
            | Transition::SettleMapBatch { settlement, .. }
            | Transition::SettleReduce { settlement, .. }
            | Transition::SettleReduceGroup { settlement, .. } => {
                let mut state = retained?;
                if let Some(retained) = &state.settlement {
                    return (retained == &settlement).then_some((state, None));
                }
                let write = self.row(phase, &state.intent, Some(&settlement))?;
                state.settlement = Some(settlement);
                Some((state, Some(write)))
            }
        }
    }
}

pub fn record_progress(run: &mut Value, task: &str, phase: Phase, settled: bool, now_ms: u64) {
    run["updated_at"] = json!(now_ms);
    run["research_progress"] = json!({
        "schema_version":1,"run_id":task,"stage":"survey",
        "activity":format!("{}_{}", phase.name(), if settled {"response_recorded"} else {"dispatch_intent"})
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesis_reserves_only_after_the_map_charge_and_exact_evidence() {
        let request = BirthRequest {
            direction: "Compare fixture methods".into(),
            lang: "en".into(),
            n_ideas: 3,
            seed_arxiv_ids: vec!["paper-1".into(), "paper-2".into(), "paper-3".into()],
            conversation_id: "conversation".into(),
            source_tool: "0".repeat(64),
            model: "fixture".into(),
            primary_judges: 2,
            discovery: None,
        };
        let map_intent = Intent {
            request_sha256: "1".repeat(64),
            evidence_sha256: "2".repeat(64),
            paper_ids: request.seed_arxiv_ids.clone(),
            nonce: "3".repeat(32),
            reserved_tokens: 4_000,
        };
        let settlement = Settlement {
            request_sha256: map_intent.request_sha256.clone(),
            nonce: map_intent.nonce.clone(),
            model: request.model.clone(),
            usage: json!({"total_tokens":178,"prompt_tokens":137,"completion_tokens":41,"calls":1}),
            response: json!({"map_summary":{}}),
        };
        let next = |reserved_tokens, evidence_sha256: String| {
            Transition::ReserveSynthesis(Intent {
                request_sha256: "4".repeat(64),
                evidence_sha256,
                paper_ids: request.seed_arxiv_ids.clone(),
                nonce: "5".repeat(32),
                reserved_tokens,
            })
        };
        let evidence = "6".repeat(64);
        let ledger = |observe_terminal| {
            let mut ledger = MapLedger {
                binding: "fixture-binding".into(),
                request: request.clone(),
                retained_map: Some(State {
                    intent: map_intent.clone(),
                    settlement: Some(settlement.clone()),
                }),
                retained_batches: Vec::new(),
                retained_synthesis: None,
                retained_multi_synthesis: None,
                multi_synthesis_witness: None,
                retained_reduce: None,
                retained_reduce_groups: Vec::new(),
                reduction_witness: None,
                synthesis_input_hash: Some(evidence.clone()),
                observed: 0,
                observed_charge: 0,
                max_tokens: Some(5_000),
                deadline: None,
            };
            let prefix = "fixture-journal-";
            let intent = ledger.row(Phase::Map, &map_intent, None).unwrap();
            ledger
                .observe(
                    prefix,
                    &json!({
                        "version":1,"key":intent.key(prefix),"value":intent.value
                    }),
                )
                .unwrap();
            if observe_terminal {
                let terminal = ledger
                    .row(Phase::Map, &map_intent, Some(&settlement))
                    .unwrap();
                ledger
                    .observe(
                        prefix,
                        &json!({
                            "version":1,"key":terminal.key(prefix),"value":terminal.value
                        }),
                    )
                    .unwrap();
            }
            ledger
        };
        assert!(ledger(false)
            .transition(next(4_822, evidence.clone()), 0)
            .is_none());
        assert!(ledger(true)
            .transition(next(4_823, evidence.clone()), 0)
            .is_none());
        assert!(ledger(true)
            .transition(next(4_822, "7".repeat(64)), 0)
            .is_none());
        let (_, write) = ledger(true)
            .transition(next(4_822, evidence.clone()), 0)
            .unwrap();
        let write = write.unwrap();
        assert_eq!(write.ordinal, 2);
        assert_eq!(write.value["reserved_tokens"], 4_822);
        assert_eq!(write.value["account_observed_tokens"], 178);
        assert_eq!(write.value["producer_id"], map_intent.nonce);
    }
}
