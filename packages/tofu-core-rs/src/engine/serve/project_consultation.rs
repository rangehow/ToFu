//! Single-call, tool-free execution of a storage-admitted project consultation.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::{ProviderPort, ProviderRequest, StreamItem, ToolPort};
use crate::engine::types::{EffectClass, ProviderOutcome, ToolCall, ToolRun};
use std::sync::atomic::{AtomicBool, Ordering};
use tofu_contracts::project_model_settlement::{
    ModelSettlement, WorkerClaim as SettlementClaim, FIELD,
};

pub(super) const MARKER: &str = "_projectConsultationV1";

pub(super) struct Admission<'a> {
    client: &'a StorageV2Client,
    owner: u64,
    project: &'a str,
    assignment: &'a str,
    conversation: &'a str,
    turn: &'a str,
    attempt: &'a str,
    model: &'a str,
    pub(super) brief: &'a str,
    event: &'a Value,
    claim: &'a WorkerClaim,
    deadline: f64,
    cap: u64,
}

impl<'a> Admission<'a> {
    pub(super) fn read(
        client: &'a StorageV2Client,
        owner: u64,
        config: &'a Value,
        start: &'a Value,
        task: &str,
        claim: &'a WorkerClaim,
    ) -> Option<Self> {
        let marker = &config[PROJECT_DISPATCH_ADMISSION_KEY];
        let reservation = &start["projectModelReservation"];
        let event = &reservation["event"];
        let cap = reservation["tokens"].as_u64()?;
        let deadline = reservation["deadline"].as_f64()?;
        if marker["owner"] != owner
            || reservation["transactionalSettlement"] != true
            || event["root_task_id"] != task
            || event["attempt_task_id"] != task
            || event["attempt_ordinal"] != 1
            || event["phase"] != "dispatch_intent"
            || event["reserved_tokens"] != cap
            || config["executionLimits"]
                != json!({
                    "max_tokens":cap,"max_model_requests":1,"max_tool_calls":0,"deadline":deadline
                })
        {
            return None;
        }
        Some(Self {
            client,
            owner,
            project: marker["projectPath"].as_str()?,
            assignment: marker["assignmentId"].as_str()?,
            conversation: start["conversationId"].as_str()?,
            turn: start["turnId"].as_str()?,
            attempt: start["attemptId"].as_str()?,
            model: config["model"].as_str()?,
            brief: reservation["brief"].as_str()?,
            event,
            claim,
            deadline,
            cap,
        })
    }

    pub(super) fn output_cap(&self) -> u64 {
        // Charge the UTF-8 byte count as a conservative upper bound for text,
        // plus the same message framing the normal context estimator charges.
        let framing = estimate_messages_tokens(&[Message::text(Role::User, "")]);
        self.cap
            .saturating_sub((self.brief.len() as u64).saturating_add(framing))
    }

    fn settle(&self, used: Option<u64>) -> Result<(), String> {
        let task = self.event["root_task_id"]
            .as_str()
            .ok_or("project task missing")?;
        let request = json!({"user_id":self.owner,"project_path":self.project,(FIELD):ModelSettlement {
            assignment_id:self.assignment.to_owned(), conversation_id:self.conversation.to_owned(),
            turn_id:self.turn.to_owned(), attempt_id:self.attempt.to_owned(), task_id:task.to_owned(),
            worker_claim:SettlementClaim {worker_id:self.claim.worker_id.clone(),fencing_token:self.claim.fencing_token},
            intent:self.event.clone(), used_tokens:used,
        }});
        let response = self
            .client
            .command(
                "project.dispatch.commit",
                request.as_object(),
                Some(&format!("project-model-settle:{task}")),
                None,
            )
            .map_err(|error| error.code)?;
        if response["ok"] == true {
            Ok(())
        } else {
            Err("Project model settlement was not acknowledged".into())
        }
    }
}

pub(super) struct SingleCall<'a> {
    inner: &'a dyn ProviderPort,
    admission: &'a Admission<'a>,
    attempted: AtomicBool,
}

impl<'a> SingleCall<'a> {
    pub(super) fn new(inner: &'a dyn ProviderPort, admission: &'a Admission<'a>) -> Self {
        Self {
            inner,
            admission,
            attempted: AtomicBool::new(false),
        }
    }
}

impl ProviderPort for SingleCall<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let admission = self.admission;
        if self.attempted.swap(true, Ordering::AcqRel)
            || request.round != 1
            || request.model != admission.model
            || request.messages.len() != 1
            || *request.messages[0] != Message::text(Role::User, admission.brief)
        {
            return ProviderOutcome::Internal {
                detail: "Project consultation model allowance refused".into(),
            };
        }
        let task = admission.event["root_task_id"].as_str().unwrap_or("");
        let Ok(proof) =
            verify_worker_claim_state(admission.client, task, admission.claim, now_unix_ms())
        else {
            return ProviderOutcome::Internal {
                detail: "Project consultation lost its worker publication fence".into(),
            };
        };
        if proof["ok"] != true {
            return ProviderOutcome::Internal {
                detail: "Project consultation lost its worker publication fence".into(),
            };
        }
        if worker_cancellation_requested(&proof) || cancel.is_cancelled() {
            return unspent_cancellation(admission);
        }
        if admission.output_cap() == 0 {
            return ProviderOutcome::Internal {
                detail: match admission.settle(Some(0)) {
                    Ok(()) => "Project consultation budget cannot fit its input".into(),
                    Err(error) => format!("Project model settlement failed: {error}"),
                },
            };
        }
        let remaining = admission.deadline - now_unix_ms() as f64 / 1000.0;
        let Some(delay) = Duration::try_from_secs_f64(remaining)
            .ok()
            .filter(|delay| !delay.is_zero())
        else {
            cancel.cancel("project_dispatch_deadline");
            return unspent_cancellation(admission);
        };
        let result = thread::scope(|scope| {
            let (done, stop) = std::sync::mpsc::channel::<()>();
            let deadline_cancel = cancel.clone();
            scope.spawn(move || {
                if stop.recv_timeout(delay) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    deadline_cancel.cancel("project_dispatch_deadline");
                }
            });
            let result = self.inner.stream(
                request,
                &mut |item| {
                    if !matches!(item, StreamItem::ToolCall(_)) {
                        on_item(item);
                    }
                },
                cancel,
            );
            drop(done);
            result
        });
        let usage = match &result {
            ProviderOutcome::Completed { usage, .. } => usage["total_tokens"].as_u64(),
            _ => None,
        };
        if let Err(error) = admission.settle(usage) {
            return ProviderOutcome::Internal {
                detail: format!("Project model settlement failed: {error}"),
            };
        }
        match &result {
            ProviderOutcome::Completed { tool_calls, .. }
                if !tool_calls.is_empty() || usage.is_none_or(|tokens| tokens > admission.cap) =>
            {
                ProviderOutcome::Internal {
                    detail: "Project consultation returned tools or unconfirmed token use".into(),
                }
            }
            _ => result,
        }
    }
}

fn unspent_cancellation(admission: &Admission<'_>) -> ProviderOutcome {
    match admission.settle(Some(0)) {
        Ok(()) => ProviderOutcome::Cancelled {
            partial_text: String::new(),
        },
        Err(error) => ProviderOutcome::Internal {
            detail: format!("Project model settlement failed: {error}"),
        },
    }
}

pub(super) struct NoTools {
    pub(super) planner: bool,
}

impl ToolPort for NoTools {
    fn planner_text_only(&self) -> bool {
        self.planner
    }

    fn effect_class(&self, _name: &str) -> EffectClass {
        EffectClass::ReadOnly
    }
    fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        ToolRun::RefusedBeforeEntry {
            reason: "Project consultation admits zero tools".into(),
        }
    }
}
