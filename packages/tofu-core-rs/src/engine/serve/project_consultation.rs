//! Single-call, tool-free execution of a storage-admitted project consultation.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::{ProviderPort, ProviderRequest, StreamItem, ToolPort};
use crate::engine::types::{EffectClass, ProviderOutcome, ToolCall, ToolRun};
use std::sync::atomic::{AtomicBool, Ordering};
use tofu_contracts::project_dispatch::DispatchDocument;

pub(super) const MARKER: &str = "_projectConsultationV1";

pub(super) struct Admission<'a> {
    client: &'a StorageV2Client,
    owner: u64,
    project: &'a str,
    assignment: &'a str,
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
        let hashed = format!("{:x}", Sha256::digest(self.assignment.as_bytes()));
        let requests = [self.assignment, hashed.as_str()].map(|id| {
            let query = json!({"user_id":self.owner,"project_path":self.project,"collection":"assignments","id":id});
            ("project.dispatch.get".to_owned(), query.as_object().cloned())
        });
        let [direct, segmented] = self.client.query_many(&requests, None).try_into()
            .map_err(|_| "incomplete project assignment reads")?;
        let mut document = DispatchDocument::resolve_envelopes(
            self.assignment, &hashed,
            direct.map_err(|error: tofu_storage_client::StorageError| error.code)?,
            segmented.map_err(|error: tofu_storage_client::StorageError| error.code)?,
        )
        .map_err(|_| "project assignment identity changed before settlement")?
        .ok_or("project assignment version missing")?;
        if document.record()["modelAttempts"] != json!([self.event]) {
            return Err("project model intent changed before settlement".into());
        }
        let mut event = self.event.clone();
        event["phase"] = json!("settled");
        event["usage_complete"] = json!(used.is_some());
        event["reported_tokens"] = json!(used.unwrap_or(0));
        event["account_observed_tokens"] = json!(used.unwrap_or(0));
        document.record_mut()["modelAttempts"] = json!([event]);
        let patch = json!({
            "user_id":self.owner,"project_path":self.project,
            "changes":[{"collection":"assignments","id":document.storage_id,
                "expected_version":document.version,"value":document.stored_value()}]
        });
        let task = self.event["root_task_id"]
            .as_str()
            .ok_or("project task missing")?;
        self.client
            .command(
                "project.dispatch.commit",
                patch.as_object(),
                Some(&format!("project-model-settle:{task}")),
                None,
            )
            .map_err(|error| error.code)?;
        Ok(())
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
            || request.messages != [Message::text(Role::User, admission.brief)]
        {
            return ProviderOutcome::Internal {
                detail: "Project consultation model allowance refused".into(),
            };
        }
        let task = admission.event["root_task_id"].as_str().unwrap_or("");
        if !verify_worker_claim_state(admission.client, task, admission.claim, now_unix_ms())
            .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
            || cancel.is_cancelled()
        {
            return ProviderOutcome::Internal {
                detail: "Project consultation lost its worker publication fence".into(),
            };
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
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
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

pub(super) struct NoTools;
impl ToolPort for NoTools {
    fn effect_class(&self, _name: &str) -> EffectClass {
        EffectClass::ReadOnly
    }
    fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        ToolRun::RefusedBeforeEntry {
            reason: "Project consultation admits zero tools".into(),
        }
    }
}
