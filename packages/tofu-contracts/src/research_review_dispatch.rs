//! Research discovery judge admission and settlement values for both storage authorities.
//! The caller commits each transition and its physical model journal row atomically.
//! An acknowledged intent is a one-shot lease and is never reissued.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

use crate::research_discovery::{ModelJournal, PublicationEvidence};

const MAX_PRIMARY_JUDGES: u8 = 3;
pub const STATE: &str = "review_dispatch_v1";
pub const JOB_KIND: &str = "research-discovery-review";

pub fn review_job_id(owner: u64, task: &str, version: u64) -> String {
    format!("research-review:{owner}:{task}:{version}")
}

pub fn protocol() -> &'static str {
    static PROTOCOL: OnceLock<String> = OnceLock::new();
    PROTOCOL.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../contracts/research_model_budget_v1.schema.json"
        ))
        .expect("Research budget contract");
        contract["x-tofu-review-dispatch"]
            .as_str()
            .expect("Research review dispatch protocol")
            .to_owned()
    })
}

pub fn scoped_task(owner: u64, key: &str) -> Option<&str> {
    key.strip_prefix(&format!("{owner}:")).filter(|task| {
        !task.is_empty()
            && task.len() <= 160
            && task
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    })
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
    Reserve(ReserveJudge),
    Settle(SettleJudge),
}

pub struct ReviewedRun {
    journal: ModelJournal,
    state: ReviewState,
    expected_native_rows: Vec<JournalWrite>,
    native_cursor: usize,
    original_prefix_checked: bool,
    max_tokens: Option<u64>,
    deadline: Option<f64>,
}

impl ReviewedRun {
    pub fn key_prefix(&self) -> &str {
        self.journal.key_prefix()
    }

    pub fn load(
        user: u64,
        task: &str,
        key: String,
        run: &Value,
        budget: &Value,
        claim: &Value,
        producer_id: &str,
        hash: impl Fn(&[u8]) -> String,
    ) -> Option<Self> {
        let checkpoint = &run["checkpoint"];
        let plan: FrozenPlan =
            serde_json::from_value(checkpoint["evaluation_plan_v1"].clone()).ok()?;
        if run["request"]["model"] != plan.model {
            return None;
        }
        let tokens =
            ["harvest", "survey", "ideate"]
                .into_iter()
                .try_fold(0u64, |total, stage| {
                    total.checked_add(
                        checkpoint["stages"][stage]["artifact"]["usage"]["total_tokens"]
                            .as_u64()?,
                    )
                })?;
        let evidence = PublicationEvidence::from_ideation(run, tokens, &hash)?;
        let journal = evidence.journal(user, task, key, run, budget, claim, hash)?;
        if journal.binding() != plan.budget_binding_digest {
            return None;
        }
        let mut state = ReviewState::new(plan, producer_id.to_owned(), tokens).ok()?;
        let mut expected_native_rows = Vec::new();
        if !run["checkpoint"][STATE].is_null() {
            let retained: ReviewState =
                serde_json::from_value(run["checkpoint"][STATE].clone()).ok()?;
            if retained.producer_id != producer_id || retained.policy != state.policy {
                return None;
            }
            for receipt in &retained.settled {
                expected_native_rows
                    .push(state.reserve(receipt.request.clone(), None, None, 0).ok()?);
                expected_native_rows.push(state.settle(receipt.receipt.clone()).ok()??);
            }
            if let Some(pending) = &retained.pending {
                expected_native_rows
                    .push(state.reserve(pending.request.clone(), None, None, 0).ok()?);
            }
            if state != retained {
                return None;
            }
        }
        Some(Self {
            journal,
            state,
            expected_native_rows,
            native_cursor: 0,
            original_prefix_checked: false,
            max_tokens: budget["execution_limits"]["max_tokens"].as_u64(),
            deadline: budget["execution_limits"]["deadline"].as_f64(),
        })
    }

    pub fn observe(&mut self, row: &Value) -> Option<()> {
        if row["value"]["attempt_ordinal"].as_u64()? <= self.state.policy.previous_attempt_ordinal {
            if self.original_prefix_checked {
                return None;
            }
            return self.journal.observe(row);
        }
        self.check_original_prefix()?;
        let expected = self.expected_native_rows.get(self.native_cursor)?;
        if row["version"] != 1
            || row["key"] != expected.key(self.journal.key_prefix())
            || row["value"] != expected.value
        {
            return None;
        }
        self.native_cursor += 1;
        Some(())
    }

    fn check_original_prefix(&mut self) -> Option<()> {
        if !self.original_prefix_checked {
            if !self.journal.distinct_producer(&self.state.producer_id)
                || !self.journal.matches_prefix(
                    self.state.policy.previous_attempt_ordinal,
                    self.state.original_tokens,
                )
            {
                return None;
            }
            self.original_prefix_checked = true;
        }
        Some(())
    }

    pub fn fully_settled(mut self, total_tokens: u64) -> bool {
        self.native_cursor == self.expected_native_rows.len()
            && self.check_original_prefix().is_some()
            && self.state.pending.is_none()
            && self.state.settled.len() >= usize::from(self.state.policy.primary_judges)
            && self.state.consumed_tokens == total_tokens
    }

    pub fn transition(
        mut self,
        command: Transition,
        now_ms: u64,
    ) -> Result<(ReviewState, Option<JournalWrite>), AdmissionError> {
        if self.native_cursor != self.expected_native_rows.len()
            || self.check_original_prefix().is_none()
        {
            return Err(AdmissionError::InvalidPolicy);
        }
        let row = match command {
            Transition::Reserve(request) => {
                Some(
                    self.state
                        .reserve(request, self.max_tokens, self.deadline, now_ms)?,
                )
            }
            Transition::Settle(receipt) => self.state.settle(receipt)?,
        };
        Ok((self.state, row))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenPlan {
    pub model: String,
    pub primary_judges: u8,
    pub budget_binding_digest: String,
    pub previous_attempt_ordinal: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReserveJudge {
    pub slot: u8,
    pub request_digest: String,
    pub nonce: String,
    pub reserved_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettleJudge {
    pub slot: u8,
    pub request_digest: String,
    pub nonce: String,
    pub attempt_ordinal: u64,
    pub model: String,
    pub response: Value,
    pub usage: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingJudge {
    pub request: ReserveJudge,
    pub attempt_ordinal: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewState {
    pub policy: FrozenPlan,
    pub producer_id: String,
    pub original_tokens: u64,
    pub consumed_tokens: u64,
    pub pending: Option<PendingJudge>,
    pub settled: Vec<SettledJudge>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettledJudge {
    pub request: ReserveJudge,
    pub receipt: SettleJudge,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionError {
    InvalidPolicy,
    SlotAlreadyEntered,
    RequestChanged,
    BudgetExceeded,
    DeadlineExceeded,
    InvalidUsage,
}

pub struct JournalWrite {
    pub ordinal: u64,
    pub key_phase: &'static str,
    pub value: Value,
}

impl JournalWrite {
    pub fn key(&self, prefix: &str) -> String {
        format!("{prefix}{:020}-{}", self.ordinal, self.key_phase)
    }
}

fn lower_hex(value: &str, bytes: usize) -> bool {
    value.len() == 2 * bytes
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl ReviewState {
    pub fn new(
        policy: FrozenPlan,
        producer_id: String,
        confirmed_tokens: u64,
    ) -> Result<Self, AdmissionError> {
        if policy.model.trim().is_empty()
            || !lower_hex(&policy.budget_binding_digest, 32)
            || !lower_hex(&producer_id, 16)
            || !(1..=MAX_PRIMARY_JUDGES).contains(&policy.primary_judges)
            || policy.previous_attempt_ordinal == 0
            || policy.previous_attempt_ordinal > i64::MAX as u64 - u64::from(MAX_PRIMARY_JUDGES)
        {
            return Err(AdmissionError::InvalidPolicy);
        }
        Ok(Self {
            policy,
            producer_id,
            original_tokens: confirmed_tokens,
            consumed_tokens: confirmed_tokens,
            pending: None,
            settled: Vec::new(),
        })
    }

    fn journal_row(
        &self,
        pending: &PendingJudge,
        phase: &str,
        reported: u64,
        observed: u64,
    ) -> Value {
        json!({
            "schema_version":1,
            "binding_sha256":self.policy.budget_binding_digest,
            "producer_id":self.producer_id,
            "attempt_ordinal":pending.attempt_ordinal,
            "attempt_task_id":format!("research-review:{}", pending.request.request_digest),
            "phase":phase,
            "usage_complete":phase=="settled",
            "reserved_tokens":pending.request.reserved_tokens,
            "reported_tokens":reported,
            "account_observed_tokens":observed,
        })
    }

    pub fn reserve(
        &mut self,
        request: ReserveJudge,
        max_tokens: Option<u64>,
        deadline: Option<f64>,
        now_ms: u64,
    ) -> Result<JournalWrite, AdmissionError> {
        if self.pending.is_some()
            || self
                .settled
                .iter()
                .any(|receipt| receipt.receipt.slot == request.slot)
        {
            return Err(AdmissionError::SlotAlreadyEntered);
        }
        let maximum_slot = if self.policy.primary_judges == 2 {
            MAX_PRIMARY_JUDGES
        } else {
            self.policy.primary_judges
        };
        let next_slot =
            u8::try_from(self.settled.len() + 1).map_err(|_| AdmissionError::RequestChanged)?;
        if request.slot != next_slot
            || request.slot > maximum_slot
            || !lower_hex(&request.request_digest, 32)
            || !lower_hex(&request.nonce, 16)
            || request.reserved_tokens == 0
        {
            return Err(AdmissionError::RequestChanged);
        }
        if deadline
            .is_some_and(|deadline| !deadline.is_finite() || now_ms as f64 / 1000.0 >= deadline)
        {
            return Err(AdmissionError::DeadlineExceeded);
        }
        let reserved = self
            .consumed_tokens
            .checked_add(request.reserved_tokens)
            .ok_or(AdmissionError::BudgetExceeded)?;
        if max_tokens.is_some_and(|max| reserved > max) {
            return Err(AdmissionError::BudgetExceeded);
        }
        let ordinal = self
            .policy
            .previous_attempt_ordinal
            .checked_add(u64::from(request.slot))
            .ok_or(AdmissionError::InvalidPolicy)?;
        let pending = PendingJudge {
            request,
            attempt_ordinal: ordinal,
        };
        let value = self.journal_row(&pending, "dispatch_intent", 0, self.consumed_tokens);
        self.pending = Some(pending);
        Ok(JournalWrite {
            ordinal,
            key_phase: "dispatch_intent",
            value,
        })
    }

    pub fn settle(&mut self, receipt: SettleJudge) -> Result<Option<JournalWrite>, AdmissionError> {
        if let Some(existing) = self
            .settled
            .iter()
            .find(|row| row.receipt.slot == receipt.slot)
        {
            if existing.receipt == receipt {
                return Ok(None);
            }
            return Err(AdmissionError::RequestChanged);
        }
        let pending = self
            .pending
            .as_ref()
            .ok_or(AdmissionError::RequestChanged)?;
        if pending.request.slot != receipt.slot
            || pending.request.request_digest != receipt.request_digest
            || pending.request.nonce != receipt.nonce
            || pending.attempt_ordinal != receipt.attempt_ordinal
            || self.policy.model != receipt.model
        {
            return Err(AdmissionError::RequestChanged);
        }
        let tokens = receipt.usage["total_tokens"]
            .as_u64()
            .ok_or(AdmissionError::InvalidUsage)?;
        let input = receipt.usage["prompt_tokens"]
            .as_u64()
            .ok_or(AdmissionError::InvalidUsage)?;
        let output = receipt.usage["completion_tokens"]
            .as_u64()
            .ok_or(AdmissionError::InvalidUsage)?;
        if input.checked_add(output) != Some(tokens)
            || !(receipt.response.is_object() || receipt.response.is_string())
        {
            return Err(AdmissionError::InvalidUsage);
        }
        // Preserve actual provider usage even if it exceeded the original
        // reservation. The next reservation uses this complete charge.
        let observed = self
            .consumed_tokens
            .checked_add(tokens)
            .ok_or(AdmissionError::InvalidUsage)?;
        let value = self.journal_row(pending, "settled", tokens, observed);
        let ordinal = pending.attempt_ordinal;
        let request = pending.request.clone();
        self.pending = None;
        self.consumed_tokens = observed;
        self.settled.push(SettledJudge { request, receipt });
        Ok(Some(JournalWrite {
            ordinal,
            key_phase: "terminal",
            value,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(ch: char, len: usize) -> String {
        std::iter::repeat_n(ch, len).collect()
    }

    fn sample_plan(primary_judges: u8) -> FrozenPlan {
        FrozenPlan {
            model: "gpt-5".into(),
            primary_judges,
            budget_binding_digest: hex('a', 64),
            previous_attempt_ordinal: 3,
        }
    }

    fn sample_reserve(slot: u8, reserved_tokens: u64) -> ReserveJudge {
        ReserveJudge {
            slot,
            request_digest: hex('b', 64),
            nonce: hex('c', 32),
            reserved_tokens,
        }
    }

    #[test]
    fn protocol_job_id_and_scoped_task_enforce_format_and_owner_scope() {
        assert!(!protocol().is_empty());
        assert_eq!(review_job_id(7, "task-1", 2), "research-review:7:task-1:2");
        assert_eq!(scoped_task(7, "7:task_1.a-b"), Some("task_1.a-b"));
        assert_eq!(scoped_task(8, "7:task_1"), None);
        assert_eq!(scoped_task(7, "7:"), None);
        assert_eq!(scoped_task(7, "7:bad/path"), None);
    }

    #[test]
    fn review_state_enforces_policy_sequential_slots_budgets_deadlines_and_idempotent_settle() {
        // Invalid policies rejected.
        assert_eq!(
            ReviewState::new(
                FrozenPlan {
                    primary_judges: 0,
                    ..sample_plan(2)
                },
                hex('d', 32),
                500
            )
            .unwrap_err(),
            AdmissionError::InvalidPolicy
        );
        assert_eq!(
            ReviewState::new(sample_plan(2), "not-hex".into(), 500).unwrap_err(),
            AdmissionError::InvalidPolicy
        );
        assert_eq!(
            ReviewState::new(
                FrozenPlan {
                    previous_attempt_ordinal: 0,
                    ..sample_plan(2)
                },
                hex('d', 32),
                500
            )
            .unwrap_err(),
            AdmissionError::InvalidPolicy
        );

        let mut state = ReviewState::new(sample_plan(2), hex('d', 32), 500).expect("valid state");

        // Out-of-order slot, deadline exceeded, and budget exceeded are refused.
        assert_eq!(
            state
                .reserve(sample_reserve(2, 100), Some(1000), Some(2000.0), 1_000_000)
                .err()
                .expect("skipping slot 1 rejected"),
            AdmissionError::RequestChanged
        );
        assert_eq!(
            state
                .reserve(sample_reserve(1, 100), Some(1000), Some(1000.0), 1_000_000)
                .err()
                .expect("at/past deadline rejected"),
            AdmissionError::DeadlineExceeded
        );
        assert_eq!(
            state
                .reserve(sample_reserve(1, 501), Some(1000), Some(2000.0), 1_000_000)
                .err()
                .expect("exceeding max_tokens rejected"),
            AdmissionError::BudgetExceeded
        );

        // Slot 1 reserve succeeds and blocks concurrent second reserve.
        let r1 = sample_reserve(1, 200);
        let w1 = state
            .reserve(r1.clone(), Some(1000), Some(2000.0), 1_000_000)
            .expect("slot 1 reserved");
        assert_eq!(w1.ordinal, 4);
        assert_eq!(w1.key_phase, "dispatch_intent");
        assert_eq!(w1.key("7:t-"), "7:t-00000000000000000004-dispatch_intent");
        assert_eq!(
            state
                .reserve(sample_reserve(2, 100), Some(1000), Some(2000.0), 1_000_000)
                .err()
                .expect("pending slot blocks concurrent reserve"),
            AdmissionError::SlotAlreadyEntered
        );

        // Settle rejects mismatched usage sum, mismatched model, or non-object/non-string response.
        let bad_usage = SettleJudge {
            slot: 1,
            request_digest: r1.request_digest.clone(),
            nonce: r1.nonce.clone(),
            attempt_ordinal: 4,
            model: "gpt-5".into(),
            response: json!({"score": 8}),
            usage: json!({"prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 999}),
        };
        assert_eq!(
            state
                .settle(bad_usage)
                .err()
                .expect("bad usage sum rejected"),
            AdmissionError::InvalidUsage
        );

        let valid_settle = SettleJudge {
            slot: 1,
            request_digest: r1.request_digest.clone(),
            nonce: r1.nonce.clone(),
            attempt_ordinal: 4,
            model: "gpt-5".into(),
            response: json!({"score": 8}),
            usage: json!({"prompt_tokens": 180, "completion_tokens": 70, "total_tokens": 250}),
        };
        let sw1 = state
            .settle(valid_settle.clone())
            .expect("settle succeeds")
            .expect("terminal journal write emitted");
        assert_eq!(sw1.key_phase, "terminal");
        assert_eq!(state.consumed_tokens, 750);
        assert!(state.pending.is_none());

        // Exact replay of settled receipt is idempotent (Ok(None)); mutated replay errors.
        assert!(state
            .settle(valid_settle.clone())
            .expect("idempotent replay")
            .is_none());
        let mut tampered_settle = valid_settle;
        tampered_settle.response = json!({"score": 1});
        assert_eq!(
            state
                .settle(tampered_settle)
                .err()
                .expect("mutated replay rejected"),
            AdmissionError::RequestChanged
        );

        // Re-entering settled slot 1 is refused.
        assert_eq!(
            state
                .reserve(r1, Some(2000), None, 0)
                .err()
                .expect("re-entering settled slot rejected"),
            AdmissionError::SlotAlreadyEntered
        );

        // With primary_judges == 2, slots 2 and tie-breaker slot 3 are allowed, slot 4 is refused.
        for slot in [2u8, 3u8] {
            let r = sample_reserve(slot, 100);
            let w = state
                .reserve(r.clone(), Some(2000), None, 0)
                .expect("reserve slot");
            let s = SettleJudge {
                slot,
                request_digest: r.request_digest,
                nonce: r.nonce,
                attempt_ordinal: w.ordinal,
                model: "gpt-5".into(),
                response: json!("ok"),
                usage: json!({"prompt_tokens": 50, "completion_tokens": 50, "total_tokens": 100}),
            };
            assert!(state.settle(s).expect("settle slot").is_some());
        }
        assert_eq!(
            state
                .reserve(sample_reserve(4, 100), Some(2000), None, 0)
                .err()
                .expect("slot 4 exceeds MAX_PRIMARY_JUDGES"),
            AdmissionError::RequestChanged
        );
    }
}
