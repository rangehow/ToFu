//! Shared accepted-attempt and source-retirement validation for native journals.
//! Storage supplies owner-filtered observations under its transaction locks.
//! These rules never open authority or write rows; pending retirement uses the
//! common kernel writer-death proof and preserves the original frozen invoice.
use crate::checkpoint_journal::{Error, Handoff, Header, ResumeLineage};
use serde_json::Value;

pub fn validate_resume_target(owner: u64, request: &Handoff<'_>) -> Result<(), Error> {
    let target = request.target_header["task_id"]
        .as_str()
        .ok_or(Error::Invalid)?;
    let lineage = request.lineage;
    if request.target_header["owner_user_id"].as_u64() != Some(owner)
        || request.target_snapshot["owner_user_id"].as_u64() != Some(owner)
        || request.target_snapshot["task_id"] != target
        || target == lineage.source_task_id
        || request.source_header["task_id"] != lineage.source_task_id
        || !matches!(
            request.target_header["phase"].as_str(),
            Some("completed" | "tools_pending")
        )
        || (request.target_header["phase"] == "tools_pending")
            != (request.target_snapshot.get("tools_pending") == Some(&Value::Bool(true)))
        || request.target_header["lease_generation"] != 1
        || request.target_header["lease"]
            .as_str()
            .is_none_or(str::is_empty)
        || request.target_header["epoch"] != request.source_header["epoch"]
        || request.target_header["binding"] != request.source_header["binding"]
        || request.target_header["next_round"] != request.source_header["next_round"]
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

pub fn validate_resume_lineage(
    lineage: &ResumeLineage,
    target: &str,
    accepted: &Value,
    source_attempt: &Value,
    turn: &Value,
) -> Result<(), Error> {
    let receipt = &accepted["config"]["_resumeSource"];
    if accepted["attemptId"] != lineage.target_attempt_id
        || accepted["taskId"] != target
        || accepted["conversationId"] != lineage.conversation_id
        || accepted["turnId"] != lineage.turn_id
        || accepted["status"] != "running"
        || !matches!(
            accepted["operation"].as_str(),
            Some("continue" | "checkpoint_resume" | "answer_guidance")
        )
        || source_attempt["attemptId"] != lineage.source_attempt_id
        || source_attempt["taskId"] != lineage.source_task_id
        || source_attempt["conversationId"] != lineage.conversation_id
        || source_attempt["turnId"] != lineage.turn_id
        || !matches!(
            source_attempt["status"].as_str(),
            Some("interrupted" | "truncated" | "failed")
        )
        || receipt.as_object().is_none_or(|fields| fields.len() != 4)
        || receipt["attemptId"] != lineage.source_attempt_id
        || receipt["taskId"] != lineage.source_task_id
        || receipt["status"] != source_attempt["status"]
        || receipt["cause"].as_str().is_none()
        || turn["turnId"] != lineage.turn_id
        || turn["conversationId"] != lineage.conversation_id
        || turn["currentAttemptId"] != lineage.target_attempt_id
        || turn["status"] != "running"
    {
        return Err(Error::Ineligible);
    }
    Ok(())
}

pub struct Retirement<'a> {
    expected_version: u64,
    header: &'a Value,
    phase: &'a str,
    prove_writer_death: bool,
}
impl<'a> Retirement<'a> {
    pub fn new(
        owner: u64,
        task: &'a str,
        expected_version: u64,
        header: &'a Value,
        phase: &'a str,
        prove_writer_death: bool,
    ) -> Result<Self, Error> {
        if expected_version == 0
            || header["task_id"] != task
            || header["owner_user_id"].as_u64() != Some(owner)
            || header["phase"] != "terminal"
            || !header["lease"].is_null()
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            expected_version,
            header,
            phase,
            prove_writer_death,
        })
    }
    /// Call before reading the potentially large saved snapshot.
    pub fn validate_header(&self, observed: &Header) -> Result<(), Error> {
        if observed.version != self.expected_version {
            return Err(Error::Conflict);
        }
        let actual = &observed.value;
        if actual["phase"] != self.phase {
            return Err(Error::Ineligible);
        }
        match self.phase {
            "completed" if actual["lease"].is_null() => {}
            "tools_pending" if actual["lease"].as_str().is_some_and(|v| !v.is_empty()) => {
                let writer = actual.get("writer_process").ok_or(Error::Ineligible)?;
                if self.prove_writer_death && !crate::checkpoint_writer::quiescent(writer)? {
                    return Err(Error::Ineligible);
                }
            }
            _ => return Err(Error::Ineligible),
        }
        Ok(())
    }
    /// Complete validation against the same transaction-fenced header.
    pub fn validate_snapshot(
        &self,
        observed: &Header,
        snapshot: Option<&Value>,
    ) -> Result<(), Error> {
        let mut actual = observed.value.clone();
        if self.phase == "tools_pending" {
            let snapshot = snapshot.ok_or(Error::Ineligible)?;
            if let Some(invoice) = crate::checkpoint_journal::handoff_wallet_invoice(snapshot)? {
                actual["wallet_settlement"] = invoice;
            }
        }
        actual["phase"] = Value::String("terminal".into());
        actual["lease"] = Value::Null;
        if actual != *self.header {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_lineage() -> ResumeLineage {
        ResumeLineage {
            source_task_id: "src-task".into(),
            target_attempt_id: "att-2".into(),
            source_attempt_id: "att-1".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            reserved_micro: 0,
        }
    }

    fn sample_header(task: &str, phase: &str, lease: Value) -> Value {
        json!({
            "owner_user_id": 7,
            "task_id": task,
            "phase": phase,
            "lease": lease,
            "lease_generation": 1,
            "epoch": "ep-1",
            "binding": "bind-1",
            "next_round": 2,
        })
    }

    #[test]
    fn validate_resume_target_accepts_valid_and_rejects_every_contract_mismatch() {
        let lineage = sample_lineage();
        let src_hdr = sample_header("src-task", "terminal", Value::Null);
        let tgt_hdr = sample_header("tgt-task", "completed", json!("tok-1"));
        let tgt_snap = json!({"owner_user_id": 7, "task_id": "tgt-task"});

        let valid = Handoff {
            lineage: &lineage,
            source_version: 2,
            source_header: &src_hdr,
            target_header: &tgt_hdr,
            target_snapshot: &tgt_snap,
        };
        assert_eq!(validate_resume_target(7, &valid), Ok(()));

        // tools_pending requires tools_pending: true in snapshot
        let pending_hdr = sample_header("tgt-task", "tools_pending", json!("tok-1"));
        let pending_snap =
            json!({"owner_user_id": 7, "task_id": "tgt-task", "tools_pending": true});
        assert_eq!(
            validate_resume_target(
                7,
                &Handoff {
                    target_header: &pending_hdr,
                    target_snapshot: &pending_snap,
                    ..valid
                }
            ),
            Ok(())
        );
        // Missing tools_pending bool in snapshot -> Invalid
        assert_eq!(
            validate_resume_target(
                7,
                &Handoff {
                    target_header: &pending_hdr,
                    ..valid
                }
            ),
            Err(Error::Invalid)
        );

        // Foreign owner, self-resume cycle (target == source), wrong phase, generation != 1, empty lease, binding drift
        assert_eq!(validate_resume_target(8, &valid), Err(Error::Invalid));

        let cycle_hdr = sample_header("src-task", "completed", json!("tok-1"));
        let cycle_snap = json!({"owner_user_id": 7, "task_id": "src-task"});
        assert_eq!(
            validate_resume_target(
                7,
                &Handoff {
                    target_header: &cycle_hdr,
                    target_snapshot: &cycle_snap,
                    ..valid
                }
            ),
            Err(Error::Invalid)
        );

        let mut bad_gen = tgt_hdr.clone();
        bad_gen["lease_generation"] = json!(2);
        assert_eq!(
            validate_resume_target(
                7,
                &Handoff {
                    target_header: &bad_gen,
                    ..valid
                }
            ),
            Err(Error::Invalid)
        );

        let mut empty_lease = tgt_hdr.clone();
        empty_lease["lease"] = json!("");
        assert_eq!(
            validate_resume_target(
                7,
                &Handoff {
                    target_header: &empty_lease,
                    ..valid
                }
            ),
            Err(Error::Invalid)
        );

        let mut bad_binding = tgt_hdr.clone();
        bad_binding["binding"] = json!("other-bind");
        assert_eq!(
            validate_resume_target(
                7,
                &Handoff {
                    target_header: &bad_binding,
                    ..valid
                }
            ),
            Err(Error::Invalid)
        );
    }

    #[test]
    fn validate_resume_lineage_checks_accepted_source_attempt_receipt_and_turn() {
        let lineage = sample_lineage();
        let accepted = json!({
            "attemptId": "att-2",
            "taskId": "tgt-task",
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "status": "running",
            "operation": "checkpoint_resume",
            "config": {
                "_resumeSource": {
                    "attemptId": "att-1",
                    "taskId": "src-task",
                    "status": "interrupted",
                    "cause": "network_drop",
                }
            }
        });
        let source_attempt = json!({
            "attemptId": "att-1",
            "taskId": "src-task",
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "status": "interrupted",
        });
        let turn = json!({
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "currentAttemptId": "att-2",
            "status": "running",
        });

        assert_eq!(
            validate_resume_lineage(&lineage, "tgt-task", &accepted, &source_attempt, &turn),
            Ok(())
        );

        // Wrong operation, wrong source status, extra receipt field, mismatched turn attempt all refuse with Ineligible
        let mut bad_op = accepted.clone();
        bad_op["operation"] = json!("new_turn");
        assert_eq!(
            validate_resume_lineage(&lineage, "tgt-task", &bad_op, &source_attempt, &turn),
            Err(Error::Ineligible)
        );

        let mut bad_src_status = source_attempt.clone();
        bad_src_status["status"] = json!("completed");
        assert_eq!(
            validate_resume_lineage(&lineage, "tgt-task", &accepted, &bad_src_status, &turn),
            Err(Error::Ineligible)
        );

        let mut extra_receipt = accepted.clone();
        extra_receipt["config"]["_resumeSource"]["extra"] = json!(true);
        assert_eq!(
            validate_resume_lineage(&lineage, "tgt-task", &extra_receipt, &source_attempt, &turn),
            Err(Error::Ineligible)
        );

        let mut bad_turn = turn.clone();
        bad_turn["currentAttemptId"] = json!("att-other");
        assert_eq!(
            validate_resume_lineage(&lineage, "tgt-task", &accepted, &source_attempt, &bad_turn),
            Err(Error::Ineligible)
        );
    }

    #[test]
    fn retirement_validates_version_phase_writer_liveness_and_header_equality() {
        let retired_hdr = sample_header("src-task", "terminal", Value::Null);
        // Zero expected_version or non-terminal header -> Invalid
        assert_eq!(
            Retirement::new(7, "src-task", 0, &retired_hdr, "completed", true).err(),
            Some(Error::Invalid)
        );
        let non_term = sample_header("src-task", "completed", Value::Null);
        assert_eq!(
            Retirement::new(7, "src-task", 2, &non_term, "completed", true).err(),
            Some(Error::Invalid)
        );

        // Completed retirement succeeds on exact match, refuses version drift (Conflict), wrong phase (Ineligible), and header drift (Conflict)
        let ret = Retirement::new(7, "src-task", 2, &retired_hdr, "completed", true).unwrap();
        let observed = Header {
            version: 2,
            value: sample_header("src-task", "completed", Value::Null),
        };
        assert_eq!(ret.validate_header(&observed), Ok(()));
        assert_eq!(ret.validate_snapshot(&observed, None), Ok(()));

        let wrong_ver = Header {
            version: 3,
            value: observed.value.clone(),
        };
        assert_eq!(ret.validate_header(&wrong_ver), Err(Error::Conflict));

        let held_completed = Header {
            version: 2,
            value: sample_header("src-task", "completed", json!("active-lease")),
        };
        assert_eq!(ret.validate_header(&held_completed), Err(Error::Ineligible));

        let mut drifted_val = observed.value.clone();
        drifted_val["epoch"] = json!("ep-2");
        let drifted = Header {
            version: 2,
            value: drifted_val,
        };
        assert_eq!(ret.validate_snapshot(&drifted, None), Err(Error::Conflict));

        // tools_pending with live writer process is refused when prove_writer_death=true
        let live_writer = crate::checkpoint_writer::capture().expect("linux writer identity");
        let mut pending_retired = retired_hdr.clone();
        pending_retired["writer_process"] = live_writer.clone();
        let mut observed_pending_val = sample_header("src-task", "tools_pending", json!("tok"));
        observed_pending_val["writer_process"] = live_writer;
        let observed_pending = Header {
            version: 2,
            value: observed_pending_val,
        };

        let ret_strict =
            Retirement::new(7, "src-task", 2, &pending_retired, "tools_pending", true).unwrap();
        assert_eq!(
            ret_strict.validate_header(&observed_pending),
            Err(Error::Ineligible)
        );

        // Missing writer_process on tools_pending -> Ineligible
        let mut no_writer_val = observed_pending.value.clone();
        no_writer_val
            .as_object_mut()
            .unwrap()
            .remove("writer_process");
        let no_writer = Header {
            version: 2,
            value: no_writer_val,
        };
        assert_eq!(
            ret_strict.validate_header(&no_writer),
            Err(Error::Ineligible)
        );

        // When prove_writer_death=false, header passes, and missing snapshot -> Ineligible
        let ret_unproven =
            Retirement::new(7, "src-task", 2, &pending_retired, "tools_pending", false).unwrap();
        assert_eq!(ret_unproven.validate_header(&observed_pending), Ok(()));
        assert_eq!(
            ret_unproven.validate_snapshot(&observed_pending, None),
            Err(Error::Ineligible)
        );
    }
}
