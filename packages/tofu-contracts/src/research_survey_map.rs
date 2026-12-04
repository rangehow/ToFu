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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Map,
    Synthesis,
}

impl Phase {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Map => JOB_KIND,
            Self::Synthesis => SYNTHESIS_JOB,
        }
    }

    pub fn job_id(self, owner: u64, task: &str) -> String {
        format!("{}:{owner}:{task}", self.kind())
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::Synthesis => "synthesis",
        }
    }

    pub fn state_key(self) -> &'static str {
        match self {
            Self::Map => STATE,
            Self::Synthesis => SYNTHESIS_STATE,
        }
    }

    pub fn response_key(self) -> &'static str {
        match self {
            Self::Map => "map_summary",
            Self::Synthesis => "synthesis",
        }
    }

    pub fn ordinal(self) -> u64 {
        match self {
            Self::Map => 1,
            Self::Synthesis => 2,
        }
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
}

impl Transition {
    pub fn phase(&self) -> Phase {
        match self {
            Self::Reserve(_) | Self::Settle(_) => Phase::Map,
            Self::ReserveSynthesis(_) | Self::SettleSynthesis(_) => Phase::Synthesis,
        }
    }

    pub fn is_settlement(&self) -> bool {
        matches!(self, Self::Settle(_) | Self::SettleSynthesis(_))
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

/// The next phase can reuse an acknowledged map only if it covers all of the
/// sources frozen at birth. The authority also requires both physical rows.
pub fn synthesis_input(task: &str, run: &Value) -> Option<Value> {
    let request = admission(task, run)?;
    let state: State = serde_json::from_value(run["checkpoint"][STATE].clone()).ok()?;
    let receipt = state.settlement.as_ref()?;
    usage_tokens(receipt, &request, &state.intent)?;
    let map = &receipt.response["map_summary"];
    (state.intent.paper_ids == request.seed_arxiv_ids
        && map["summary"]["paper_ids"] == json!(state.intent.paper_ids)
        && ["summary", "support", "counterevidence"].iter().all(|key| {
            map["summary"][*key]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
        })
        && map["matrix"].is_array())
    .then(|| map.clone())
}

pub struct MapLedger {
    binding: String,
    request: BirthRequest,
    retained_map: Option<State>,
    retained_synthesis: Option<State>,
    synthesis_input_hash: Option<String>,
    observed: usize,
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
            retained_synthesis: serde_json::from_value(run["checkpoint"][SYNTHESIS_STATE].clone())
                .ok()?,
            synthesis_input_hash: synthesis_input(task, run)
                .map(|input| hash(&birth::sorted_bytes(input))),
            observed: 0,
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
        let (producer, prior_charge) = match phase {
            Phase::Map => (&intent.nonce, 0),
            Phase::Synthesis => {
                let map = self.retained_map.as_ref()?;
                (&map.intent.nonce, self.settled_map_tokens()?)
            }
        };
        let account_observed = prior_charge.checked_add(tokens)?;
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

    fn settled_map_tokens(&self) -> Option<u64> {
        let map = self.retained_map.as_ref()?;
        usage_tokens(map.settlement.as_ref()?, &self.request, &map.intent)
    }

    pub fn observe(&mut self, prefix: &str, value: &Value) -> Option<()> {
        let (phase, retained, terminal) = match self.observed {
            0 => (Phase::Map, self.retained_map.as_ref()?, false),
            1 => (Phase::Map, self.retained_map.as_ref()?, true),
            2 => (Phase::Synthesis, self.retained_synthesis.as_ref()?, false),
            3 => (Phase::Synthesis, self.retained_synthesis.as_ref()?, true),
            _ => return None,
        };
        if phase == Phase::Synthesis
            && (Some(&retained.intent.evidence_sha256) != self.synthesis_input_hash.as_ref()
                || retained.intent.paper_ids != self.request.seed_arxiv_ids)
        {
            return None;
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
        Some(())
    }

    pub fn transition(
        mut self,
        event: Transition,
        now_ms: u64,
    ) -> Option<(State, Option<JournalWrite>)> {
        let rows = |state: &Option<State>| {
            state
                .as_ref()
                .map_or(0, |state| 1 + usize::from(state.settlement.is_some()))
        };
        if self.observed != rows(&self.retained_map) + rows(&self.retained_synthesis) {
            return None;
        }
        let phase = event.phase();
        let charged = match phase {
            Phase::Map if self.retained_synthesis.is_none() => 0,
            Phase::Map => return None,
            Phase::Synthesis => {
                self.synthesis_input_hash.as_ref()?;
                self.settled_map_tokens()?
            }
        };
        let retained = match phase {
            Phase::Map => self.retained_map.take(),
            Phase::Synthesis => self.retained_synthesis.take(),
        };
        match event {
            Transition::Reserve(intent) | Transition::ReserveSynthesis(intent) => {
                if retained.is_some()
                    || (phase == Phase::Synthesis
                        && (Some(&intent.evidence_sha256) != self.synthesis_input_hash.as_ref()
                            || intent.paper_ids != self.request.seed_arxiv_ids))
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
                        charged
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
            Transition::Settle(settlement) | Transition::SettleSynthesis(settlement) => {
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
                retained_synthesis: None,
                synthesis_input_hash: Some(evidence.clone()),
                observed: 0,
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
