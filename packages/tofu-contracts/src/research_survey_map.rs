//! Paid Survey map frontier for a verified cached harvest. Both authorities use
//! the existing physical model journal and commit the response with its charge.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::research_discovery_birth::{self as birth, BirthRequest, PLAN};
use crate::research_review_dispatch::JournalWrite;

pub const PROTOCOL: &str = "research-survey-map/v1";
pub const JOB_KIND: &str = "research-survey-map";
pub const STATE: &str = "survey_map_v1";

pub fn job_id(owner: u64, task: &str) -> String {
    format!("research-survey-map:{owner}:{task}")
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

pub struct MapLedger {
    binding: String,
    request: BirthRequest,
    retained: Option<State>,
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
            retained: serde_json::from_value(run["checkpoint"][STATE].clone()).ok()?,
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

    fn row(&self, intent: &Intent, settlement: Option<&Settlement>) -> Option<JournalWrite> {
        let tokens = match settlement {
            Some(settlement) => usage_tokens(settlement, &self.request, intent)?,
            None => 0,
        };
        let settled = settlement.is_some();
        Some(JournalWrite {
            ordinal: 1,
            key_phase: if settled {
                "terminal"
            } else {
                "dispatch_intent"
            },
            value: json!({"schema_version":1,"binding_sha256":self.binding,
                "producer_id":intent.nonce,"attempt_ordinal":1,
                "attempt_task_id":format!("research-survey-map:{}", intent.request_sha256),
                "phase":if settled {"settled"} else {"dispatch_intent"}, "usage_complete":settled,
                "reserved_tokens":intent.reserved_tokens,"reported_tokens":tokens,"account_observed_tokens":tokens}),
        })
    }

    pub fn observe(&mut self, prefix: &str, value: &Value) -> Option<()> {
        let retained = self.retained.as_ref()?;
        let settlement = match self.observed {
            0 => None,
            1 => Some(retained.settlement.as_ref()?),
            _ => return None,
        };
        let expected = self.row(&retained.intent, settlement)?;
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
        if self.observed
            != self
                .retained
                .as_ref()
                .map_or(0, |state| 1 + usize::from(state.settlement.is_some()))
        {
            return None;
        }
        match event {
            Transition::Reserve(intent) => {
                if self.retained.is_some()
                    || !lower_hex(&intent.request_sha256, 64)
                    || !lower_hex(&intent.evidence_sha256, 64)
                    || intent.paper_ids.is_empty()
                    || !intent.paper_ids.iter().enumerate().all(|(index, paper)| {
                        self.request.seed_arxiv_ids.contains(paper)
                            && !intent.paper_ids[..index].contains(paper)
                    })
                    || !lower_hex(&intent.nonce, 32)
                    || intent.reserved_tokens == 0
                    || self
                        .max_tokens
                        .is_some_and(|budget| intent.reserved_tokens > budget)
                    || self
                        .deadline
                        .is_some_and(|deadline| now_ms as f64 / 1000.0 >= deadline)
                {
                    return None;
                }
                let write = self.row(&intent, None)?;
                Some((
                    State {
                        intent,
                        settlement: None,
                    },
                    Some(write),
                ))
            }
            Transition::Settle(settlement) => {
                let mut state = self.retained.take()?;
                if let Some(retained) = &state.settlement {
                    return (retained == &settlement).then_some((state, None));
                }
                let write = self.row(&state.intent, Some(&settlement))?;
                state.settlement = Some(settlement);
                Some((state, Some(write)))
            }
        }
    }
}

pub fn record_progress(run: &mut Value, task: &str, settled: bool, now_ms: u64) {
    run["updated_at"] = json!(now_ms);
    run["research_progress"] = json!({
        "schema_version":1,"run_id":task,"stage":"survey",
        "activity":if settled {"map_response_recorded"} else {"map_dispatch_intent"}
    });
}
