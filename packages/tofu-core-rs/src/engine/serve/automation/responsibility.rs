//! Resume the exact child of a fenced responsibility occurrence using the
//! existing project consultation Turn and worker admission contracts.

use super::*;
use tofu_contracts::project_dispatch::{DispatchDocument, RESPONSIBILITIES_NAMESPACE};
use tofu_contracts::project_responsibility::{child_settlement, Occurrence};

pub(super) const ACTION: &str = "project.responsibility.run";
pub(super) const STEP: &str = "responsibility";

pub(super) fn has_effect(run: &Value) -> bool {
    run["actions"].get(ACTION).is_some()
        && matches!(
            run["steps"][STEP]["status"].as_str(),
            Some("dispatching" | "waiting_agent" | "reconciliation_required")
        )
}

pub(super) fn progress(
    run: &Run<'_>,
    current: &Value,
    cancel: &CancelToken,
) -> Result<Option<Value>, String> {
    let state = &current["steps"][STEP];
    let owner = run.ctx.owner_user_id;
    let occurrence = Occurrence::effect(current, owner, run.tenant)?;
    let key = format!(
        "{owner}:{:x}",
        Sha256::digest(occurrence.project.as_bytes())
    );
    let record = run.query(
        "record.get",
        json!({"user_id":owner,"namespace":RESPONSIBILITIES_NAMESPACE,"key":key}),
    )?;
    let record = &record["value"];
    let index = occurrence
        .record_index(record, current, owner, run.tenant)
        .ok_or("Responsibility record differs from its frozen grant")?;
    let view = &record["responsibilities"][index]["view"];
    let entry = view["occurrences"]
        .as_array()
        .ok_or("Responsibility ledger is missing")?
        .iter()
        .find(|entry| entry["occurrenceId"] == occurrence.id);
    let now = now_secs();
    let expired = current["deadlineAt"]
        .as_f64()
        .is_some_and(|deadline| now >= deadline)
        || entry
            .and_then(|entry| entry["deadline"].as_f64())
            .is_some_and(|deadline| now >= deadline);
    let withdrawing = expired
        || current["status"] == "cancelling"
        || cancel.reason().is_some()
        || matches!(view["state"].as_str(), Some("cancelled" | "expired"));
    if withdrawing && current["status"] != "cancelling" {
        let reason = if expired {
            "deadline_exceeded"
        } else {
            "responsibility_withdrawn"
        };
        let change = json!({"run":current,"reason":reason,"now":now});
        return request_cancel_op(&change)
            .map(Some)
            .map_err(|error| error.message);
    }
    let status = match entry {
        None if withdrawing || view["state"] != "active" => "cancelled",
        None => "unknown",
        Some(entry) => {
            if let Some(id) = entry["assignmentId"].as_str() {
                run.child(current, &occurrence, id, withdrawing)?
            } else {
                match entry["status"].as_str() {
                    Some("cancelled") => "cancelled",
                    Some("failed") => "failed",
                    _ => "unknown",
                }
            }
        }
    };
    if (status == "running" && state["status"] == "waiting_agent")
        || (status == "unknown" && state["status"] == "reconciliation_required")
    {
        return Ok(None);
    }
    let mut args = json!({"run":current,"step_id":STEP,"fence":run.fence,"now":now});
    if status == "unknown" {
        args["uncertain"] = json!(true);
        args["error"] = json!({"code":"responsibility_effect_unconfirmed","message":"The occurrence has no confirmable child settlement"});
        return record_failure_op(&args)
            .map(Some)
            .map_err(|error| error.message);
    }
    args["output"] = json!({"responsibilityId":occurrence.responsibility_id,"occurrenceId":occurrence.id,"status":status});
    record_output_op(&args)
        .map(Some)
        .map_err(|error| error.message)
}

impl Run<'_> {
    fn query(&self, operation: &str, payload: Value) -> Result<Value, String> {
        self.ctx
            .client
            .query(operation, payload.as_object(), None, None)
            .map_err(|error| format!("{operation}: {}", error.message))
    }

    fn child(
        &self,
        run: &Value,
        occurrence: &Occurrence<'_>,
        id: &str,
        withdrawing: bool,
    ) -> Result<&'static str, String> {
        let owner = self.ctx.owner_user_id;
        let project = occurrence.project;
        let hash = format!("{:x}", Sha256::digest(id.as_bytes()));
        let args = |id: &str| json!({"user_id":owner,"project_path":project,"collection":"assignments","id":id});
        let direct = self.query("project.dispatch.get", args(id))?;
        let segmented = self.query("project.dispatch.get", args(&hash))?;
        let mut document = DispatchDocument::resolve_envelopes(id, &hash, direct, segmented)
            .map_err(|_| "Responsibility assignment identity differs")?
            .ok_or("Responsibility child grant is missing")?;
        let child = document.record();
        if child["grant"]["owner"] != owner
            || child["grant"]["tenant"] != run["tenantId"]
            || child["request"]["projectPath"] != project
        {
            return Err("Responsibility child escaped the frozen project grant".into());
        }
        let recipient = child["request"]["recipientId"]
            .as_str()
            .ok_or("Responsibility recipient is missing")?
            .to_owned();
        let mut association = child["execution"].clone();
        if withdrawing && child["grant"]["revoked"] == false {
            let revision = child["grant"]["revision"]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                .ok_or("Responsibility child grant revision is invalid")?;
            document.record_mut()["grant"]["revision"] = json!(revision);
            document.record_mut()["grant"]["revoked"] = json!(true);
            let patch = json!({"user_id":owner,"project_path":project,"changes":[{
                "collection":"assignments","id":document.storage_id,"expected_version":document.version,"value":document.stored_value(),
            }]});
            let replay = format!("responsibility-revoke:{id}:{}", document.version);
            self.ctx
                .client
                .command(
                    "project.dispatch.commit",
                    patch.as_object(),
                    Some(&replay),
                    None,
                )
                .map_err(|error| error.message)?;
        }
        let child = document.record();
        let withdrawn = withdrawing || child["grant"]["revoked"] == true;
        if association.is_null() {
            if withdrawn {
                return Ok("cancelled");
            }
            let recipient_state = self.query(
                "conversation.get",
                json!({"user_id":owner,"conv_id":recipient,"derive_messages":false}),
            )?;
            let revision = recipient_state["metadata"]["rev"]
                .as_u64()
                .ok_or("Responsibility recipient revision is missing")?;
            let payload = json!({
                "user_id":owner,"conversation_id":recipient,"command_id":format!("project-dispatch:{id}"),
                "dispatch_mode":"project_dispatch_birth_v1","expected_conversation_revision":revision,
                "project_birth":{"project_path":project,"tenant":child["grant"]["tenant"],"assignment_id":id,"assignment_version":document.version},
            });
            let command = format!(
                "project-consultation-birth:{id}:{}:{revision}",
                document.version
            );
            match self.ctx.client.command(
                "turn.create_pair",
                payload.as_object(),
                Some(&command),
                None,
            ) {
                Ok(reply) if reply["aborted"] == true => return Ok("cancelled"),
                Ok(reply) => association = reply["projectExecution"].clone(),
                Err(error) if error.code == "database_conflict" => return Ok("running"),
                Err(error) => return Err(error.message),
            }
        }
        let id_attempt = association["attemptId"]
            .as_str()
            .ok_or("Responsibility child Attempt is missing")?;
        let attempt = self.query(
            "turn.attempt.get",
            json!({"user_id":owner,"attempt_id":id_attempt,"include_execution_config":true}),
        )?;
        let admission = &attempt["config"][PROJECT_DISPATCH_ADMISSION_KEY];
        if attempt["attemptId"] != id_attempt
            || attempt["turnId"] != association["turnId"]
            || attempt["conversationId"] != recipient
            || admission["owner"] != owner
            || admission["assignmentId"] != id
            || admission["projectPath"] != project
            || admission["tenant"] != child["grant"]["tenant"]
            || !attempt["config"][super::super::project_consultation::MARKER].is_string()
        {
            return Err("Responsibility child Attempt differs from its admitted grant".into());
        }
        let task = format!("conversation-attempt:{id_attempt}");
        match attempt["status"].as_str() {
            Some("pending" | "running") if withdrawn && attempt["taskId"] == task => {
                let payload = json!({"user_id":owner,"task_id":task,"now_ms":now_unix_ms(),"reason":"project_responsibility_withdrawn"});
                let command = format!("responsibility-cancel:{id_attempt}");
                let job = self.query("worker_job.get", json!({"user_id":owner,"task_id":task}))?;
                if job["payload"]["attemptId"] != id_attempt
                    || job["payload"]["turnId"] != association["turnId"]
                {
                    return Err(
                        "Responsibility cancellation target differs from its Attempt".into(),
                    );
                }
                if !worker_cancellation_requested(&job) {
                    self.ctx
                        .client
                        .command(
                            "worker_job.request_cancel",
                            payload.as_object(),
                            Some(&command),
                            None,
                        )
                        .map_err(|error| error.message)?;
                }
                Ok("running")
            }
            Some("pending") if attempt["taskId"].is_null() || attempt["taskId"] == "" => {
                let mut payload = json!({"user_id":owner,"attempt_id":id_attempt,"principal":run["principal"],"project_assignment":id});
                let command = if withdrawn {
                    payload["cancel_staged_project_assignment"] = json!(true);
                    format!("project-assignment-cancel-unstarted:{id_attempt}")
                } else {
                    format!("project-consultation-queue:{id_attempt}")
                };
                let queued = match self.ctx.client.command(
                    "turn.attempt.dispatch_worker",
                    payload.as_object(),
                    Some(&command),
                    None,
                ) {
                    Ok(queued) => queued,
                    Err(error) if error.code == "database_conflict" => return Ok("running"),
                    Err(error) => return Err(error.message),
                };
                if queued["attempt"]["attemptId"] != id_attempt
                    || queued["attempt"]["taskId"] != task
                {
                    return Err("Responsibility dispatch returned a different job".into());
                }
                Ok("running")
            }
            Some("pending" | "running") if attempt["taskId"] == task => Ok("running"),
            Some("completed" | "failed" | "cancelled" | "aborted") => {
                Ok(match child_settlement(child, &attempt, withdrawn) {
                    "completed" => "succeeded",
                    "failed" => "failed",
                    "cancelled" => "cancelled",
                    _ => "unknown",
                })
            }
            _ => Ok("unknown"),
        }
    }
}
