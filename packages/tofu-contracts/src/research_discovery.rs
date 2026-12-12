//! Shared retained evidence for publishing a completed, budgeted discovery prefix.
//! The selected authority checks this evidence and process death within its publication transaction.

use serde_json::{Map, Value};
use std::sync::OnceLock;

use crate::research_review_dispatch::{ReviewState, ReviewedRun, STATE};

pub const RUNS: &str = "research.runs.v1";
pub const BUDGETS: &str = "research.model_budget_bindings.v1";
pub const OWNERS: &str = "research.discovery_execution_owners.v1";
pub const JOURNAL: &str = "research.physical_model_attempts.v1";

fn publication_contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    &CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/research_model_budget_v1.schema.json"
        ))
        .expect("Research budget contract")
    })["x-tofu-publication"]
}

pub fn publication_protocol() -> &'static str {
    publication_contract()["protocol"]
        .as_str()
        .expect("Research publication protocol")
}

pub fn acknowledged_publication_protocol() -> &'static str {
    publication_contract()["acknowledged_protocol"]
        .as_str()
        .expect("Acknowledged Research publication protocol")
}

pub fn legacy_publication_protocol() -> &'static str {
    publication_contract()["legacy_protocol"]
        .as_str()
        .expect("Legacy Research publication protocol")
}
pub const EVIDENCE_PAGE_ROWS: usize = 64;

const MAX_MODEL_RECORD_BYTES: usize = 4096;
const STAGES: [(&str, &str, &str); 4] = [
    (
        "harvest",
        "",
        "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
    ),
    (
        "survey",
        "comparison-matrix-v2",
        "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
    ),
    (
        "ideate",
        "causal-mechanism-v2",
        "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
    ),
    (
        "evaluate",
        "cross-stage-revision-v2",
        "dcdfc185aab4c12d927901d819fc264dc0ed4a4a36afb68f46f5e007c507d363",
    ),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicationEvidence {
    pub request_digest: String,
    pub stages_digest: String,
    pub total_tokens: u64,
    completed_stages: usize,
    review: Option<ReviewPublication>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReviewPublication {
    prefix_digest: String,
    state_digest: String,
    producer_id: String,
}

fn exact_fields(value: &Value, fields: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field))
    })
}

fn bounded(value: &Value) -> bool {
    serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= MAX_MODEL_RECORD_BYTES)
}

fn hex(text: &Value, length: usize) -> bool {
    text.as_str().is_some_and(|text| {
        text.len() == length
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn sorted_bytes(mut value: Value) -> Option<Vec<u8>> {
    value.sort_all_objects();
    serde_json::to_vec(&value).ok()
}

fn request_digest(run: &Value, hash: impl Fn(&[u8]) -> String) -> Option<String> {
    let mut identity = Map::new();
    for field in ["created_at", "direction", "lang", "request", "task_id"] {
        identity.insert(field.into(), run.get(field)?.clone());
    }
    Some(hash(&sorted_bytes(Value::Object(identity))?))
}

fn stages_digest(run: &Value, count: usize, hash: impl Fn(&[u8]) -> String) -> Option<String> {
    let checkpoint = &run["checkpoint"];
    if checkpoint["version"] != 1 {
        return None;
    }
    let stages = &checkpoint["stages"];
    let mut prefix = Map::new();
    for (name, version, contract) in STAGES.into_iter().take(count) {
        let stage = &stages[name];
        if stage["ok"] != true
            || stage["checkpoint_version"] != version
            || stage["checkpoint_contract"] != contract
            || !stage["artifact"].is_object()
        {
            return None;
        }
        prefix.insert(name.into(), stage.clone());
    }
    Some(hash(&sorted_bytes(Value::Object(prefix))?))
}

impl PublicationEvidence {
    pub fn from_terminal(value: &Value, hash: impl Fn(&[u8]) -> String) -> Option<Self> {
        let publish = &value["checkpoint"]["stages"]["publish"];
        if publish["ok"] != true
            || publish["checkpoint_version"] != "research-artifacts-v1"
            || publish["checkpoint_contract"]
                != "bf71544bbf13379ef2353dee5538d0c35198921682a62bf71f551b422c1f4147"
            || publish["artifact"]["confirmed"] != true
            || publish["artifact"]["rows"] != 2
        {
            return None;
        }
        let total_tokens = value["result"]["usage"]["total"]["total_tokens"].as_u64()?;
        let review = if let Some(state) = value["checkpoint"].get(STATE) {
            let review: ReviewState = serde_json::from_value(state.clone()).ok()?;
            let review_tokens = value["checkpoint"]["stages"]["evaluate"]["artifact"]
                ["review_usage"]["total_tokens"]
                .as_u64()?;
            if review.pending.is_some()
                || review.settled.is_empty()
                || total_tokens != review.consumed_tokens
                || review.consumed_tokens.checked_sub(review.original_tokens) != Some(review_tokens)
            {
                return None;
            }
            Some(ReviewPublication {
                prefix_digest: stages_digest(value, STAGES.len() - 1, &hash)?,
                state_digest: hash(&sorted_bytes(state.clone())?),
                producer_id: review.producer_id,
            })
        } else {
            None
        };
        Some(Self {
            request_digest: request_digest(value, &hash)?,
            stages_digest: stages_digest(value, STAGES.len(), hash)?,
            completed_stages: STAGES.len(),
            total_tokens,
            review,
        })
    }

    pub fn from_ideation(
        run: &Value,
        total_tokens: u64,
        hash: impl Fn(&[u8]) -> String,
    ) -> Option<Self> {
        let progress = &run["research_progress"];
        if progress["schema_version"] != 1
            || progress["run_id"] != run["task_id"]
            || progress["stage"] != "ideate"
            || !matches!(
                progress["activity"].as_str(),
                Some("stage_done" | "stage_skipped")
            )
            || !run["checkpoint"]["stages"]["evaluate"].is_null()
            || !run["checkpoint"]["stages"]["publish"].is_null()
        {
            return None;
        }
        let completed_stages = STAGES.len() - 1;
        Some(Self {
            request_digest: request_digest(run, &hash)?,
            stages_digest: stages_digest(run, completed_stages, hash)?,
            total_tokens,
            completed_stages,
            review: None,
        })
    }

    pub fn has_review_transition(&self) -> bool {
        self.review.is_some()
    }

    pub fn review_journal(
        &self,
        user: u64,
        task: &str,
        key: String,
        run: &Value,
        budget: &Value,
        owner: &Value,
        hash: impl Fn(&[u8]) -> String,
    ) -> Option<ReviewedRun> {
        let proof = self.review.as_ref()?;
        if request_digest(run, &hash)? != self.request_digest
            || stages_digest(run, STAGES.len() - 1, &hash)? != proof.prefix_digest
            || hash(&sorted_bytes(run["checkpoint"].get(STATE)?.clone())?) != proof.state_digest
        {
            return None;
        }
        ReviewedRun::load(
            user,
            task,
            key,
            run,
            budget,
            owner,
            &proof.producer_id,
            hash,
        )
    }

    pub fn journal(
        &self,
        user: u64,
        task: &str,
        task_key: String,
        run: &Value,
        budget: &Value,
        owner: &Value,
        hash: impl Fn(&[u8]) -> String,
    ) -> Option<ModelJournal> {
        if self.has_review_transition()
            || run["schema_version"] != 1
            || run["task_id"] != task
            || !matches!(run["status"].as_str(), Some("pending" | "running"))
            || !run["checkpoint"]["stages"]["publish"].is_null()
            || request_digest(run, &hash)? != self.request_digest
            || stages_digest(run, self.completed_stages, &hash)? != self.stages_digest
            || !bounded(budget)
            || !exact_fields(
                budget,
                &[
                    "schema_version",
                    "owner_user_id",
                    "task_id",
                    "source_identity_sha256",
                    "execution_limits",
                ],
            )
            || budget["schema_version"] != 1
            || budget["owner_user_id"] != user
            || budget["task_id"] != task
            || budget["source_identity_sha256"] != self.request_digest
        {
            return None;
        }
        let limits = &budget["execution_limits"];
        if !exact_fields(limits, &["max_tokens", "max_tool_calls", "deadline"])
            || !limits["max_tool_calls"].is_null()
            || (!limits["max_tokens"].is_null() && !limits["max_tokens"].is_u64())
            || (!limits["deadline"].is_null()
                && !limits["deadline"]
                    .as_f64()
                    .is_some_and(|deadline| deadline.is_finite() && deadline >= 0.0))
        {
            return None;
        }
        let binding = hash(&sorted_bytes(budget.clone())?);
        // Initial producer only. A transferred owner needs independently
        // verified predecessor claims and multi-incarnation journal lineage.
        if !bounded(owner)
            || !exact_fields(
                owner,
                &[
                    "schema_version",
                    "binding_sha256",
                    "nonce",
                    "process",
                    "replay_allowed",
                ],
            )
            || owner["schema_version"] != 1
            || owner["binding_sha256"] != binding
            || !hex(&owner["nonce"], 32)
            || !owner["process"].is_object()
            || owner["replay_allowed"] != false
        {
            return None;
        }
        Some(ModelJournal {
            binding,
            key_prefix: format!("{task_key}-"),
            producer: None,
            ordinal: 0,
            pending: None,
            total: 0,
            account_max: 0,
        })
    }
}

struct Intent {
    task: String,
    reserved: u64,
}

pub struct ModelJournal {
    binding: String,
    key_prefix: String,
    producer: Option<String>,
    ordinal: u64,
    pending: Option<Intent>,
    total: u64,
    account_max: u64,
}

pub struct JournalSummary {
    pub ordinal: u64,
    pub total: u64,
    pub producer_id: String,
    pub pending: bool,
    pub account_max: u64,
}

impl ModelJournal {
    pub fn new(binding: String, key_prefix: String) -> Self {
        Self {
            binding,
            key_prefix,
            producer: None,
            ordinal: 0,
            pending: None,
            total: 0,
            account_max: 0,
        }
    }

    pub fn summary(&self) -> Option<JournalSummary> {
        Some(JournalSummary {
            ordinal: self.ordinal,
            total: self.total,
            producer_id: self.producer.clone()?,
            pending: self.pending.is_some(),
            account_max: self.account_max,
        })
    }

    pub fn key_prefix(&self) -> &str {
        &self.key_prefix
    }

    pub fn observe(&mut self, row: &Value) -> Option<()> {
        let entry = &row["value"];
        if row["version"] != 1
            || !bounded(entry)
            || !exact_fields(
                entry,
                &[
                    "schema_version",
                    "binding_sha256",
                    "producer_id",
                    "attempt_ordinal",
                    "attempt_task_id",
                    "phase",
                    "usage_complete",
                    "reserved_tokens",
                    "reported_tokens",
                    "account_observed_tokens",
                ],
            )
            || entry["schema_version"] != 1
            || entry["binding_sha256"] != self.binding
            || !hex(&entry["producer_id"], 32)
        {
            return None;
        }
        let producer = entry["producer_id"].as_str()?;
        if self.producer.get_or_insert_with(|| producer.to_owned()) != producer {
            return None;
        }
        let ordinal = entry["attempt_ordinal"]
            .as_u64()
            .filter(|ordinal| *ordinal <= i64::MAX as u64)?;
        let phase = entry["phase"].as_str()?;
        let task = entry["attempt_task_id"]
            .as_str()
            .filter(|task| !task.is_empty() && task.chars().count() <= 160)?;
        let reserved = entry["reserved_tokens"].as_u64()?;
        let tokens = entry["reported_tokens"].as_u64()?;
        let observed = entry["account_observed_tokens"].as_u64()?;
        let key_phase = if phase == "dispatch_intent" {
            phase
        } else {
            "terminal"
        };
        if row["key"] != format!("{}{ordinal:020}-{key_phase}", self.key_prefix) {
            return None;
        }
        match phase {
            "dispatch_intent"
                if self.pending.is_none()
                    && ordinal == self.ordinal.checked_add(1)?
                    && entry["usage_complete"] == false
                    && tokens == 0 =>
            {
                self.ordinal = ordinal;
                self.pending = Some(Intent {
                    task: task.to_owned(),
                    reserved,
                });
            }
            "settled" | "voided"
                if entry["usage_complete"] == true && (phase != "voided" || tokens == 0) =>
            {
                if let Some(intent) = self.pending.take() {
                    if ordinal != self.ordinal || task != intent.task || reserved != intent.reserved
                    {
                        return None;
                    }
                } else if phase == "voided" && ordinal == self.ordinal.checked_add(1)? {
                    self.ordinal = ordinal;
                } else {
                    return None;
                }
                self.total = self.total.checked_add(tokens)?;
            }
            _ => return None,
        }
        self.account_max = self.account_max.max(observed);
        Some(())
    }

    pub fn matches_prefix(&self, ordinal: u64, tokens: u64) -> bool {
        self.ordinal == ordinal
            && self.pending.is_none()
            && self.account_max == self.total
            && self.total == tokens
    }

    pub fn distinct_producer(&self, candidate: &str) -> bool {
        self.producer
            .as_deref()
            .is_some_and(|producer| producer != candidate)
    }

    pub fn binding(&self) -> &str {
        &self.binding
    }

    pub fn finish(self, expected: &PublicationEvidence) -> bool {
        self.ordinal > 0 && self.matches_prefix(self.ordinal, expected.total_tokens)
    }
}
