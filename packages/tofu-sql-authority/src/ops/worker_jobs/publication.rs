//! Proof and cancellation rules shared by SQL publication paths. The surrounding write
//! transaction still owns the lock and any terminal or already-entered effect decision.

use super::{lease_authority, live_claim, scoped_job_row};
use crate::codec::load;
use crate::error::{fail, internal, OpResult};
use crate::params;
use crate::session::Session;
use serde_json::Value;
use tofu_contracts::conversation_dispatch::{is_conversation_job, CONVERSATION_JOB_KIND};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::ops) enum Publication {
    /// Task records, replay events and child invocation evidence lock the job key and row.
    Record,
    /// Turn writes may also be made by the planner.
    Turn,
    /// A typed owner session locks the row and cannot publish a tenant job.
    OwnerTurn,
}

/// Cancellation permits settlement, or draining work that already started, never new effects.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::ops) enum AfterCancel {
    Deny,
    DrainEntered,
    Settle,
}

fn parse_claim(proof: &Value) -> OpResult<Option<(&str, i64)>> {
    if proof.is_null() {
        return Ok(None);
    }
    if let Some(map) = proof.as_object().filter(|map| map.len() == 2) {
        let worker = map.get("worker_id").and_then(Value::as_str).filter(|id| (1..=256).contains(&id.chars().count()));
        let fence = map.get("fencing_token").and_then(Value::as_i64).filter(|token| *token > 0);
        if let (Some(worker), Some(fence)) = (worker, fence) {
            return Ok(Some((worker, fence)));
        }
    }
    fail("database_protocol_error", "Invalid worker publication claim")
}

impl Publication {
    pub(in crate::ops) fn check(
        self,
        session: &Session<'_>,
        attempt_id: &str,
        task_id: &str,
        user_id: i64,
        proof: &Value,
        after_cancel: AfterCancel,
    ) -> OpResult<()> {
        let claim = parse_claim(proof)?;
        if task_id.strip_prefix("conversation-attempt:") != Some(attempt_id) {
            if claim.is_some() || self == Self::OwnerTurn {
                return fail("database_conflict", "Attempt has no durable worker binding");
            }
            return Ok(());
        }
        let Some((worker, fence)) = claim else {
            return fail("database_conflict", "Durable attempt requires a worker claim");
        };
        if self == Self::Record {
            session.lock_key("worker_job", task_id)?;
        }
        let row = scoped_job_row(session, task_id, Some(user_id), self != Self::Turn)?;
        let lease = lease_authority(session)?;
        let refused = || fail("database_conflict", "Worker claim cannot publish this attempt");
        let Some(row) = row else { return refused() };
        if (self == Self::OwnerTurn && !row.text("tenant_id").is_empty())
            || !live_claim(Some(&row), worker, fence, &lease.epoch, lease.lease_now_ms)?
        {
            return refused();
        }
        let kind = row.text("task_kind");
        let allowed = match self {
            Self::Record => kind == CONVERSATION_JOB_KIND,
            Self::Turn | Self::OwnerTurn => is_conversation_job(&kind),
        };
        if !allowed {
            return refused();
        }
        let payload = load(row.get("payload_json"))?;
        if !payload.is_object() && crate::json::truthy(&payload) {
            return internal("job payload has no get");
        }
        if payload.get("attemptId").and_then(Value::as_str) != Some(attempt_id) {
            return refused();
        }
        if after_cancel != AfterCancel::Settle && row.int("cancel_requested_at_ms")? > 0 {
            let entered = after_cancel == AfterCancel::DrainEntered
                && session
                    .fetch_one(
                        "SELECT 1 AS entered FROM storage_generation_attempts a \
                         JOIN storage_conversation_turns t ON t.turn_id=a.turn_id \
                         WHERE a.attempt_id=? AND t.user_id=? AND a.started_at IS NOT NULL",
                        &params![attempt_id, user_id],
                    )?
                    .is_some();
            if !entered {
                return refused();
            }
        }
        Ok(())
    }
}

pub(in crate::ops) fn starts_tool_effect(event: &Value) -> bool {
    let effect = &event["executionEffect"];
    event["type"] == "tool_effect" && effect["state"] == "entered" && effect["reconciliation"].is_null()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::WorkerLeaseClock;
    use crate::error::Failure;
    use crate::schema::initialize_schema;
    use serde_json::json;

    #[test]
    fn publishing_checks_the_exact_lease_and_preserves_each_callers_authority() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        let clock = WorkerLeaseClock::default();
        let epoch = "a".repeat(32);
        let session = Session::new(&connection, &epoch, Some(&clock), true);
        initialize_schema(&session).unwrap();
        connection
            .execute(
                "INSERT INTO storage_worker_jobs (task_id,user_id,tenant_id,task_kind,payload_json,
             idempotency_key,request_digest,status,priority,available_at_ms,created_at_ms,updated_at_ms,
             claim_owner,fencing_token,lease_authority_epoch,lease_deadline_ms)
             VALUES ('conversation-attempt:a',7,'','conversation-attempt',?1,'key','digest','running',
             1,1,1,1,'w',2,?2,?3)",
                rusqlite::params![r#"{"attemptId":"a"}"#, epoch, i64::MAX],
            )
            .unwrap();
        let proof = json!({"worker_id":"w","fencing_token":2});
        let check = |scope: Publication, claim: &Value, terminal| {
            scope.check(
                &session,
                "a",
                "conversation-attempt:a",
                7,
                claim,
                if terminal { AfterCancel::Settle } else { AfterCancel::Deny },
            )
        };
        let refused =
            |result| assert!(matches!(result, Err(Failure::Storage(error)) if error.code == "database_conflict"));
        for scope in [Publication::Record, Publication::Turn, Publication::OwnerTurn] {
            check(scope, &proof, false).unwrap();
            refused(check(scope, &json!({"worker_id":"w","fencing_token":1}), false));
            refused(check(scope, &json!({"worker_id":"other","fencing_token":2}), false));
            assert!(matches!(check(scope, &json!({"worker_id":"w","fencing_token":true}), false),
                Err(Failure::Storage(error)) if error.code == "database_protocol_error"));
        }
        let update = |sql| connection.execute(sql, []).unwrap();
        update("UPDATE storage_worker_jobs SET tenant_id='tenant'");
        refused(check(Publication::OwnerTurn, &proof, false));
        check(Publication::Turn, &proof, false).unwrap();
        update("UPDATE storage_worker_jobs SET tenant_id='', task_kind='conversation-planner'");
        refused(check(Publication::Record, &proof, false));
        check(Publication::Turn, &proof, false).unwrap();
        update("UPDATE storage_worker_jobs SET task_kind='conversation-attempt', cancel_requested_at_ms=1");
        for scope in [Publication::Record, Publication::Turn, Publication::OwnerTurn] {
            refused(check(scope, &proof, false));
            check(scope, &proof, true).unwrap();
        }
        update("UPDATE storage_worker_jobs SET lease_deadline_ms=0");
        refused(check(Publication::Turn, &proof, true));
    }
}
