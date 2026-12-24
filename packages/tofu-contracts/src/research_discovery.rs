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

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    use serde_json::json;

    use super::*;

    fn test_hash(bytes: &[u8]) -> String {
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h1);
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        b"rd".hash(&mut h2);
        bytes.hash(&mut h2);
        format!(
            "{:016x}{:016x}{:016x}{:016x}",
            h1.finish(),
            h2.finish(),
            h1.finish().rotate_left(17),
            h2.finish().rotate_right(11)
        )
    }

    fn stage_entry(version: &str, contract: &str, tokens: u64) -> Value {
        json!({
            "ok": true,
            "checkpoint_version": version,
            "checkpoint_contract": contract,
            "artifact": {"usage": {"total_tokens": tokens}},
        })
    }

    fn sample_ideation_run() -> Value {
        json!({
            "schema_version": 1,
            "task_id": "run-1",
            "status": "running",
            "created_at": "2026-12-01T00:00:00Z",
            "direction": "ml-systems",
            "lang": "en",
            "request": {"model": "gpt-5"},
            "research_progress": {
                "schema_version": 1,
                "run_id": "run-1",
                "stage": "ideate",
                "activity": "stage_done",
            },
            "checkpoint": {
                "version": 1,
                "stages": {
                    "harvest": stage_entry("", STAGES[0].2, 100),
                    "survey": stage_entry(STAGES[1].1, STAGES[1].2, 200),
                    "ideate": stage_entry(STAGES[2].1, STAGES[2].2, 300),
                    "evaluate": null,
                    "publish": null,
                }
            }
        })
    }

    fn journal_row(
        prefix: &str,
        binding: &str,
        producer: &str,
        ordinal: u64,
        phase: &str,
        reserved: u64,
        reported: u64,
        observed: u64,
    ) -> Value {
        let key_phase = if phase == "dispatch_intent" {
            phase
        } else {
            "terminal"
        };
        json!({
            "version": 1,
            "key": format!("{prefix}{ordinal:020}-{key_phase}"),
            "value": {
                "schema_version": 1,
                "binding_sha256": binding,
                "producer_id": producer,
                "attempt_ordinal": ordinal,
                "attempt_task_id": format!("att-{ordinal}"),
                "phase": phase,
                "usage_complete": phase != "dispatch_intent",
                "reserved_tokens": reserved,
                "reported_tokens": reported,
                "account_observed_tokens": observed,
            }
        })
    }

    #[test]
    fn publication_protocols_and_ideation_journal_lifecycle_succeed_and_reject_tampering() {
        assert!(!publication_protocol().is_empty());
        assert!(!acknowledged_publication_protocol().is_empty());
        assert!(!legacy_publication_protocol().is_empty());

        let run = sample_ideation_run();
        let evidence = PublicationEvidence::from_ideation(&run, 600, test_hash)
            .expect("valid ideation evidence");
        assert!(!evidence.has_review_transition());

        // Missing or wrong stage contract is rejected.
        let mut bad_run = run.clone();
        bad_run["checkpoint"]["stages"]["survey"]["checkpoint_contract"] = json!("tampered");
        assert!(PublicationEvidence::from_ideation(&bad_run, 600, test_hash).is_none());

        let budget = json!({
            "schema_version": 1,
            "owner_user_id": 7,
            "task_id": "run-1",
            "source_identity_sha256": evidence.request_digest,
            "execution_limits": {
                "max_tokens": 5000,
                "max_tool_calls": null,
                "deadline": 2_000_000.0,
            }
        });
        let binding = test_hash(&sorted_bytes(budget.clone()).unwrap());
        let owner = json!({
            "schema_version": 1,
            "binding_sha256": binding,
            "nonce": "a".repeat(32),
            "process": {"pid": 123},
            "replay_allowed": false,
        });

        let mut journal = evidence
            .journal(
                7,
                "run-1",
                "7:run-1".into(),
                &run,
                &budget,
                &owner,
                test_hash,
            )
            .expect("valid journal");
        assert_eq!(journal.key_prefix(), "7:run-1-");
        assert!(journal.summary().is_none());

        // Replayed owner (replay_allowed=true) is rejected.
        let mut bad_owner = owner.clone();
        bad_owner["replay_allowed"] = json!(true);
        assert!(evidence
            .journal(
                7,
                "run-1",
                "7:run-1".into(),
                &run,
                &budget,
                &bad_owner,
                test_hash
            )
            .is_none());

        let producer = "b".repeat(32);
        let pfx = journal.key_prefix().to_owned();
        let bnd = journal.binding().to_owned();

        // Attempt 1: dispatch_intent -> settled (600 tokens).
        journal
            .observe(&journal_row(
                &pfx,
                &bnd,
                &producer,
                1,
                "dispatch_intent",
                700,
                0,
                0,
            ))
            .expect("observe intent");
        assert!(journal.summary().unwrap().pending);
        // Second intent while pending is refused.
        assert!(journal
            .observe(&journal_row(
                &pfx,
                &bnd,
                &producer,
                2,
                "dispatch_intent",
                700,
                0,
                0
            ))
            .is_none());
        journal
            .observe(&journal_row(
                &pfx, &bnd, &producer, 1, "settled", 700, 600, 600,
            ))
            .expect("observe settled");

        // Separate journal rejects a settled row whose reserved_tokens differs from its intent.
        let mut mismatch = ModelJournal::new(bnd.clone(), pfx.clone());
        mismatch
            .observe(&journal_row(
                &pfx,
                &bnd,
                &producer,
                1,
                "dispatch_intent",
                700,
                0,
                0,
            ))
            .expect("observe intent");
        assert!(mismatch
            .observe(&journal_row(
                &pfx, &bnd, &producer, 1, "settled", 999, 600, 600
            ))
            .is_none());

        // Attempt 2: standalone voided attempt without prior intent advances ordinal with 0 tokens.
        journal
            .observe(&journal_row(&pfx, &bnd, &producer, 2, "voided", 0, 0, 600))
            .expect("observe standalone voided");

        // Different producer mid-journal is refused.
        assert!(journal
            .observe(&journal_row(
                &pfx,
                &bnd,
                &"c".repeat(32),
                3,
                "voided",
                0,
                0,
                600
            ))
            .is_none());

        assert!(journal.distinct_producer(&"c".repeat(32)));
        assert!(!journal.distinct_producer(&producer));
        assert!(journal.matches_prefix(2, 600));
        assert!(journal.finish(&evidence));
    }

    #[test]
    fn from_terminal_validates_publish_stage_and_rejects_unconfirmed_rows() {
        let mut terminal = sample_ideation_run();
        terminal["checkpoint"]["stages"]["evaluate"] = stage_entry(STAGES[3].1, STAGES[3].2, 400);
        terminal["checkpoint"]["stages"]["publish"] = json!({
            "ok": true,
            "checkpoint_version": "research-artifacts-v1",
            "checkpoint_contract": "bf71544bbf13379ef2353dee5538d0c35198921682a62bf71f551b422c1f4147",
            "artifact": {"confirmed": true, "rows": 2},
        });
        terminal["result"] = json!({"usage": {"total": {"total_tokens": 1000}}});

        let ev = PublicationEvidence::from_terminal(&terminal, test_hash)
            .expect("valid terminal evidence");
        assert_eq!(ev.total_tokens, 1000);
        assert!(!ev.has_review_transition());

        terminal["checkpoint"]["stages"]["publish"]["artifact"]["rows"] = json!(1);
        assert!(PublicationEvidence::from_terminal(&terminal, test_hash).is_none());
    }
}
