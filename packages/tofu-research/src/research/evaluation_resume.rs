//! Initial discovery review stage, reconstructed from an acknowledged research prefix.
//!
//! The resident owner supplies its frozen policy and authenticated physical
//! receipts. This stage chooses the missing invocation, preserves existing
//! results, and builds the original evaluate checkpoint after review closes.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use crate::json_util::canonical_digest;

use super::published_resume::{evaluation_checkpoint, verified_artifacts};
use super::quality_eval::{
    aggregate_research_usage, eval_aggregate, eval_clean_judgement, eval_disagreement,
    eval_judge_messages, revision_identify, revision_merge_review, RESEARCH_USAGE_COUNTERS,
};

// Existing discovery judge panel and review output contract.
const MAX_JUDGES: u8 = 3;
const JUDGE_OUTPUT_TOKENS: u64 = 3500;
const TIEBREAK_SCORE_DELTA: f64 = 1.5;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenReviewPolicy {
    pub model: String,
    pub primary_judges: u8,
    pub budget_binding_digest: String,
    pub previous_attempt_ordinal: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JudgeInvocation {
    pub slot: u8,
    pub request_digest: String,
    pub model: String,
    pub messages: Vec<Value>,
    pub max_output_tokens: u64,
    pub temperature: u8,
    pub reasoning_enabled: bool,
}

#[derive(Clone, Debug, PartialEq)]
/// A completed provider result whose request, usage and settlement were checked by storage.
pub struct JudgeReceipt {
    pub slot: u8,
    pub request_digest: String,
    pub attempt_ordinal: u64,
    pub model: String,
    pub usage: Value,
    pub response: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JudgeEvidence {
    Pending {
        slot: u8,
        request_digest: String,
        attempt_ordinal: u64,
    },
    Settled(JudgeReceipt),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReviewProgress {
    Invoke(JudgeInvocation),
    AwaitingSettlement,
    NeedsRevision(Value),
    Checkpoint(Value),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewError {
    CheckpointUnavailable,
    PolicyUnavailable,
    ReceiptMismatch,
    InvalidSettledJudgement,
    InvalidRevisionEvidence,
}

/// Resolve the next step exclusively from the frozen plan and retained model
/// receipts. Accounting and writer proof are verified by the storage owner
/// before any provider invocation or terminal publication.
pub fn retained_review_progress(record: &Value) -> Result<ReviewProgress, ReviewError> {
    let checkpoint = &record["checkpoint"];
    let policy: FrozenReviewPolicy =
        serde_json::from_value(checkpoint["evaluation_plan_v1"].clone())
            .map_err(|_| ReviewError::PolicyUnavailable)?;
    let state = &checkpoint["review_dispatch_v1"];
    let review = InitialReview::prepare(record, policy.clone())?;
    if state.is_null() {
        return review.progress(&[]);
    }
    if serde_json::from_value::<FrozenReviewPolicy>(state["policy"].clone()).ok() != Some(policy) {
        return Err(ReviewError::ReceiptMismatch);
    }
    let parse = |value: &Value| {
        let slot = u8::try_from(value["slot"].as_u64()?).ok()?;
        let request_digest = value["request_digest"].as_str()?.to_owned();
        Some((slot, request_digest))
    };
    let mut receipts = Vec::new();
    for entry in state["settled"]
        .as_array()
        .ok_or(ReviewError::ReceiptMismatch)?
    {
        let raw = &entry["receipt"];
        let (slot, request_digest) = parse(raw).ok_or(ReviewError::ReceiptMismatch)?;
        let response = match &raw["response"] {
            Value::String(text) => {
                serde_json::from_str(text).map_err(|_| ReviewError::InvalidSettledJudgement)?
            }
            response => response.clone(),
        };
        receipts.push(JudgeEvidence::Settled(JudgeReceipt {
            slot,
            request_digest,
            attempt_ordinal: raw["attempt_ordinal"]
                .as_u64()
                .ok_or(ReviewError::ReceiptMismatch)?,
            model: raw["model"]
                .as_str()
                .ok_or(ReviewError::ReceiptMismatch)?
                .to_owned(),
            usage: raw["usage"].clone(),
            response,
        }));
    }
    let pending = &state["pending"];
    if !pending.is_null() {
        let (slot, request_digest) =
            parse(&pending["request"]).ok_or(ReviewError::ReceiptMismatch)?;
        receipts.push(JudgeEvidence::Pending {
            slot,
            request_digest,
            attempt_ordinal: pending["attempt_ordinal"]
                .as_u64()
                .ok_or(ReviewError::ReceiptMismatch)?,
        });
    }
    review.progress(&receipts)
}

pub struct InitialReview {
    policy: FrozenReviewPolicy,
    basis_digest: String,
    messages: Vec<Value>,
    ideas: Value,
    survey: Value,
    harvest: Value,
}

impl InitialReview {
    pub fn prepare(record: &Value, policy: FrozenReviewPolicy) -> Result<Self, ReviewError> {
        let stages = &record["checkpoint"]["stages"];
        if record["schema_version"] != 1
            || !matches!(record["status"].as_str(), Some("pending" | "running"))
            || !stages["evaluate"].is_null()
            || !stages["publish"].is_null()
        {
            return Err(ReviewError::CheckpointUnavailable);
        }
        let artifacts =
            verified_artifacts(record, 3).map_err(|_| ReviewError::CheckpointUnavailable)?;
        let [harvest, survey, ideas] = artifacts.as_slice() else {
            return Err(ReviewError::CheckpointUnavailable);
        };
        let direction = record["direction"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(ReviewError::CheckpointUnavailable)?;
        let task = record["task_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(ReviewError::CheckpointUnavailable)?;
        if policy.model.trim().is_empty()
            || record["request"]["model"] != policy.model
            || !(1..=MAX_JUDGES).contains(&policy.primary_judges)
            || policy.budget_binding_digest.len() != 64
            || !policy
                .budget_binding_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || policy.previous_attempt_ordinal == 0
        {
            return Err(ReviewError::PolicyUnavailable);
        }
        let harvest = Value::Object((*harvest).clone());
        let survey = Value::Object((*survey).clone());
        let ideas = revision_identify(&Value::Object((*ideas).clone()));
        if !harvest["arxiv_ids"].is_array()
            || !survey["survey_md"].is_string()
            || !survey["open_gaps"].is_object()
            || !ideas["accepted"].is_array()
            || !ideas["rejected"].is_array()
        {
            return Err(ReviewError::CheckpointUnavailable);
        }
        let frozen = json!({
            "corpus_arxiv_ids":harvest["arxiv_ids"], "survey_md":survey["survey_md"],
            "open_gaps":survey["open_gaps"], "accepted":ideas["accepted"],
            "rejected":ideas["rejected"], "threshold":ideas["threshold"], "gate_reached":ideas["gate_reached"],
            "retired":ideas.get("retired").cloned().unwrap_or_else(|| json!([])),
            "revision_issues":[], "survey_version":survey.get("survey_version").cloned().unwrap_or_else(|| json!(1))
        });
        let messages = eval_judge_messages(direction, &frozen);
        let basis_digest = canonical_digest(&json!({
            "task_id":task, "direction":direction, "request":record["request"],
            "harvest":harvest, "survey":survey, "ideas":ideas, "policy":policy, "version":1,
        }));
        Ok(Self {
            policy,
            basis_digest,
            messages,
            ideas,
            survey,
            harvest,
        })
    }

    fn request_digest(&self, slot: u8) -> String {
        canonical_digest(&json!({
            "basis_digest":self.basis_digest,"judge_slot":slot,"model":self.policy.model,
            "messages":self.messages,"max_output_tokens":JUDGE_OUTPUT_TOKENS,
            "temperature":0,"reasoning_enabled":false,
        }))
    }

    fn invocation(&self, slot: u8) -> JudgeInvocation {
        JudgeInvocation {
            slot,
            request_digest: self.request_digest(slot),
            model: self.policy.model.clone(),
            messages: self.messages.clone(),
            max_output_tokens: JUDGE_OUTPUT_TOKENS,
            temperature: 0,
            reasoning_enabled: false,
        }
    }

    pub fn progress(&self, evidence: &[JudgeEvidence]) -> Result<ReviewProgress, ReviewError> {
        let mut by_slot: [Option<(&JudgeReceipt, Value)>; MAX_JUDGES as usize] =
            std::array::from_fn(|_| None);
        let mut seen_slots = BTreeSet::new();
        let mut attempts = BTreeSet::new();
        let mut pending = false;
        for entry in evidence {
            let (slot, request_digest, ordinal) = match entry {
                JudgeEvidence::Pending {
                    slot,
                    request_digest,
                    attempt_ordinal,
                } => (*slot, request_digest, *attempt_ordinal),
                JudgeEvidence::Settled(receipt) => (
                    receipt.slot,
                    &receipt.request_digest,
                    receipt.attempt_ordinal,
                ),
            };
            if ordinal <= self.policy.previous_attempt_ordinal
                || !attempts.insert(ordinal)
                || !seen_slots.insert(slot)
                || slot == 0
                || *request_digest != self.request_digest(slot)
                || slot > self.policy.primary_judges
                    && !(self.policy.primary_judges == 2 && slot == 3)
            {
                return Err(ReviewError::ReceiptMismatch);
            }
            match entry {
                JudgeEvidence::Pending { .. } => pending = true,
                JudgeEvidence::Settled(receipt) => {
                    let usage = receipt
                        .usage
                        .as_object()
                        .ok_or(ReviewError::ReceiptMismatch)?;
                    if receipt.model != self.policy.model
                        || !receipt.usage["total_tokens"].is_u64()
                        || receipt.usage["budget_ignored"] == true
                        || receipt.usage["forced_final"] == true
                        || receipt.usage["unmetered_calls"]
                            .as_u64()
                            .is_some_and(|count| count > 0)
                        || RESEARCH_USAGE_COUNTERS
                            .iter()
                            .filter_map(|counter| usage.get(*counter))
                            .any(|value| {
                                value.as_u64().is_none_or(|count| {
                                    count > (i64::MAX as u64) / u64::from(MAX_JUDGES)
                                })
                            })
                    {
                        return Err(ReviewError::ReceiptMismatch);
                    }
                    let judge = eval_clean_judgement(&receipt.response, &receipt.model);
                    if judge.is_null() {
                        return Err(ReviewError::InvalidSettledJudgement);
                    }
                    by_slot[usize::from(slot - 1)] = Some((receipt, judge));
                }
            }
        }

        // A terminal result must resolve before another provider invocation.
        if pending {
            return Ok(ReviewProgress::AwaitingSettlement);
        }
        if self.policy.primary_judges == 2
            && by_slot[2].is_some()
            && (by_slot[0].is_none() || by_slot[1].is_none())
        {
            return Err(ReviewError::ReceiptMismatch);
        }

        let mut usage = json!({});
        let mut judgements = Vec::new();
        let mut last_primary = 0;
        let mut required = self.policy.primary_judges;
        let mut slot = 1;
        while slot <= required {
            let Some((receipt, judgement)) = by_slot[usize::from(slot - 1)].take() else {
                return Ok(ReviewProgress::Invoke(self.invocation(slot)));
            };
            if slot > self.policy.primary_judges && receipt.attempt_ordinal <= last_primary {
                return Err(ReviewError::ReceiptMismatch);
            }
            usage = aggregate_research_usage(&usage, &receipt.usage, None, None)["total"].clone();
            judgements.push(judgement);
            if slot <= self.policy.primary_judges {
                last_primary = last_primary.max(receipt.attempt_ordinal);
            }
            if slot == 2 && self.policy.primary_judges == 2 {
                let disagreement = eval_disagreement(&judgements);
                if disagreement["verdict_split"] == true
                    || disagreement["max_axis_delta"]
                        .as_f64()
                        .is_some_and(|delta| delta >= TIEBREAK_SCORE_DELTA)
                {
                    required = MAX_JUDGES;
                } else if by_slot[2].is_some() {
                    return Err(ReviewError::ReceiptMismatch);
                }
            }
            slot += 1;
        }
        let mut report = eval_aggregate(
            &judgements,
            i64::from(required),
            Vec::new(),
            usage.clone(),
            Some(&[]),
        );
        report["tiebreaker_used"] = json!(required > self.policy.primary_judges);
        let issues = revision_merge_review(&[], &report, 0)
            .map_err(|_| ReviewError::InvalidRevisionEvidence)?;
        if issues.iter().any(|issue| issue["status"] == "unresolved") {
            return Ok(ReviewProgress::NeedsRevision(report));
        }
        let mut artifact = report
            .as_object()
            .cloned()
            .ok_or(ReviewError::InvalidRevisionEvidence)?;
        let cycle = json!({
            "status":"complete", "revision_count":0, "next_action":"none", "issues":issues,
            "generation_budget_exhausted":self.ideas["degraded"] == true || self.ideas["usage"]["forced_final"] == true,
            "history":[{"revision":0,"ideas":self.ideas,"survey":self.survey,"harvest":self.harvest,"evaluation":report}],
        });
        let mut survey = self.survey.clone();
        survey["usage"] =
            aggregate_research_usage(&survey["usage"], &json!({}), None, None)["total"].clone();
        let mut harvest = self.harvest.clone();
        harvest["usage"] =
            aggregate_research_usage(&Value::Null, &json!({}), None, Some(&harvest["usage"]))
                ["total"]
                .clone();
        artifact.extend([
            ("research_cycle".into(), cycle),
            ("final_ideas".into(), self.ideas.clone()),
            ("final_survey".into(), survey),
            ("final_harvest".into(), harvest),
            ("survey_revision_usage".into(), Value::Object(Map::new())),
            ("retrieval_usage".into(), Value::Object(Map::new())),
            ("revision_usage".into(), Value::Object(Map::new())),
            ("review_usage".into(), usage.clone()),
            ("raw_evaluation".into(), report),
            (
                "usage".into(),
                aggregate_research_usage(&json!({}), &json!({}), Some(&usage), Some(&json!({})))
                    ["total"]
                    .clone(),
            ),
        ]);
        Ok(ReviewProgress::Checkpoint(evaluation_checkpoint(
            Value::Object(artifact),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::published_resume::prepare_atomic_publication;
    use crate::research::quality_eval::EVALUATION_AXES;

    fn source() -> Value {
        json!({
            "schema_version":1,"task_id":"research_eval_fixture","status":"running","direction":"Toy comparative method",
            "lang":"en","request":{"model":"fixture-judge"},"checkpoint":{"version":1,"stages":{
                "harvest":{"ok":true,"checkpoint_version":"",
                    "checkpoint_contract":"4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
                    "artifact":{"arxiv_ids":["2210.00001","2210.00002"],"usage":{"total_tokens":7}}},
                "survey":{"ok":true,"checkpoint_version":"comparison-matrix-v2",
                    "checkpoint_contract":"cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
                    "artifact":{"survey_md":"Compare two controlled methods","open_gaps":{},
                        "usage":{"total_tokens":8}}},
                "ideate":{"ok":true,"checkpoint_version":"causal-mechanism-v2",
                    "checkpoint_contract":"dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
                    "artifact":{"accepted":[{"idea":"Toy control"}],"rejected":[],
                        "usage":{"total_tokens":5}}}
            }}
        })
    }

    fn policy() -> FrozenReviewPolicy {
        FrozenReviewPolicy {
            model: "fixture-judge".into(),
            primary_judges: 2,
            budget_binding_digest: "a".repeat(64),
            previous_attempt_ordinal: 3,
        }
    }

    fn settled(request: JudgeInvocation, ordinal: u64, tokens: u64, vote: bool) -> JudgeEvidence {
        let scores: Map<String, Value> = EVALUATION_AXES
            .into_iter()
            .map(|axis| (axis.to_owned(), json!(4.0)))
            .collect();
        JudgeEvidence::Settled(JudgeReceipt {
            slot: request.slot,
            request_digest: request.request_digest,
            attempt_ordinal: ordinal,
            model: request.model,
            usage: json!({"calls":1,"total_tokens":tokens}),
            response: json!({"scores":scores,"worth_following_up":vote,"confidence":0.8}),
        })
    }

    #[test]
    fn a_verified_primary_is_not_reissued_and_the_review_can_publish() {
        let mut record = source();
        let plan = InitialReview::prepare(&record, policy()).unwrap();
        let ReviewProgress::Invoke(first) = plan.progress(&[]).unwrap() else {
            panic!("missing primary")
        };
        assert_eq!(first.slot, 1);
        assert!(first.messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("Compare two controlled methods"));
        let retained = settled(first, 4, 7, true);
        // A worker that reopens the plan receives only the missing request.
        let reopened = InitialReview::prepare(&record, policy()).unwrap();
        let ReviewProgress::Invoke(second) =
            reopened.progress(std::slice::from_ref(&retained)).unwrap()
        else {
            panic!("missing second primary")
        };
        let mut mocked_requests = Vec::new();
        let mut model = |request: JudgeInvocation| {
            mocked_requests.push(request.slot);
            settled(request, 5, 5, true)
        };
        let ReviewProgress::Checkpoint(stage) =
            reopened.progress(&[retained, model(second)]).unwrap()
        else {
            panic!("issue-free review must complete")
        };
        assert_eq!(mocked_requests, [2]);
        assert_eq!(stage["artifact"]["raw_evaluation"]["judge_count"], 2);
        assert_eq!(stage["artifact"]["review_usage"]["total_tokens"], 12);
        assert_eq!(stage["artifact"]["research_cycle"]["status"], "complete");
        assert_eq!(
            stage["artifact"]["final_survey"]["survey_md"],
            "Compare two controlled methods"
        );
        record["checkpoint"]["stages"]["evaluate"] = stage;
        let publication = prepare_atomic_publication(&record, 11, 10).unwrap();
        assert_eq!(publication.result["usage"]["total"]["total_tokens"], 32);
        assert_eq!(publication.result["accepted"][0]["idea"], "Toy control");
    }

    #[test]
    fn pending_and_mismatched_evidence_never_select_a_new_model_request() {
        let record = source();
        let plan = InitialReview::prepare(&record, policy()).unwrap();
        let pending = JudgeEvidence::Pending {
            slot: 2,
            request_digest: plan.request_digest(2),
            attempt_ordinal: 5,
        };
        assert_eq!(
            plan.progress(&[pending]),
            Ok(ReviewProgress::AwaitingSettlement)
        );
        let stale = settled(plan.invocation(1), 3, 7, true);
        assert_eq!(plan.progress(&[stale]), Err(ReviewError::ReceiptMismatch));
        let completed = settled(plan.invocation(1), 4, 7, true);
        let mut changed = record.clone();
        changed["checkpoint"]["stages"]["survey"]["artifact"]["survey_md"] = json!("Changed");
        let changed = InitialReview::prepare(&changed, policy()).unwrap();
        assert_eq!(
            changed.progress(&[completed]),
            Err(ReviewError::ReceiptMismatch)
        );
        let mut different_budget = policy();
        different_budget.budget_binding_digest = "b".repeat(64);
        let changed = InitialReview::prepare(&record, different_budget).unwrap();
        assert_ne!(changed.request_digest(1), plan.request_digest(1));
        let mut invalid = settled(plan.invocation(2), 5, 5, true);
        if let JudgeEvidence::Settled(receipt) = &mut invalid {
            receipt.response = json!({});
        }
        assert_eq!(
            plan.progress(&[invalid]),
            Err(ReviewError::InvalidSettledJudgement)
        );
    }

    #[test]
    fn split_judgements_select_only_the_tiebreaker_and_issues_hold_the_stage() {
        let review = InitialReview::prepare(&source(), policy()).unwrap();
        let first = settled(review.invocation(1), 4, 7, true);
        let second = settled(review.invocation(2), 5, 5, false);
        let ReviewProgress::Invoke(third) =
            review.progress(&[first.clone(), second.clone()]).unwrap()
        else {
            panic!("split decision must request a tiebreaker")
        };
        assert_eq!(third.slot, 3);
        let mut third = settled(third, 6, 6, true);
        let ReviewProgress::Checkpoint(checkpoint) = review
            .progress(&[first.clone(), second.clone(), third.clone()])
            .unwrap()
        else {
            panic!("tiebreaker resolved")
        };
        assert_eq!(
            checkpoint["artifact"]["raw_evaluation"]["tiebreaker_used"],
            true
        );
        assert_eq!(checkpoint["artifact"]["review_usage"]["total_tokens"], 18);
        if let JudgeEvidence::Settled(receipt) = &mut third {
            receipt.response["recommended_changes"] = json!([{
                "target":"survey","change":"Add a control comparison","evidence":"The comparison omits the control",
                "priority":"high",
            }]);
        }
        assert!(matches!(
            review.progress(&[first, second, third]),
            Ok(ReviewProgress::NeedsRevision(_))
        ));
    }
}
