//! Automation jobs use the resident lease and the durable state machine shared by the HTTP API.

use super::*;

mod agent;
mod clock;
mod event;
mod flow;
mod mcp_reads;
mod responsibility;
#[cfg(target_os = "linux")]
mod skill_snapshots;
#[cfg(target_os = "linux")]
mod skill_source;
mod verification;
pub(super) use agent::{load_skill_material, AgentProvider};
pub(super) use clock::execute as execute_clock;
pub(super) use event::execute as execute_event;
pub(super) use mcp_reads::McpReadScope;
use tofu_business_domains::automations::{
    contract_and_conditions::storage_schema,
    definitions_and_events::{show_task_start_time_op, validate_event_job_op},
    transitions_and_approval::{
        bind_fence_op, new_run_op, prepare_step_op, record_failure_op, record_output_op,
        repo_prefix_op, request_cancel_op,
    },
};

pub(super) const CAPABILITY: &str = "ownerScopedAutomationExecution";
pub(super) const RUN_KIND: &str = "automation-run";
pub(super) const EVENT_KIND: &str = "automation-event";
pub(super) const CLOCK_KIND: &str = "automation-clock";
fn namespace(name: &str) -> &'static Value {
    &storage_schema()["x-namespaces"][name]
}

pub(super) fn execute_run(ctx: &ServeContext, job: &Value, id: &str, claim: &WorkerClaim) {
    let (cancel, _shutdown_guard) = ctx.linked_shutdown_cancel();
    let _lease = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );
    if let Err(error) = run(ctx, job, id, claim, &cancel) {
        eprintln!("tofu-engine serve: automation run {id}: {error}");
    }
}

struct Run<'a> {
    ctx: &'a ServeContext,
    claim: &'a WorkerClaim,
    job: &'a Value,
    id: &'a str,
    key: String,
    tenant: &'a str,
    fence: Value,
}

fn now_secs() -> f64 {
    now_unix_ms() as f64 / 1000.0
}

fn run(
    ctx: &ServeContext,
    job: &Value,
    id: &str,
    claim: &WorkerClaim,
    cancel: &CancelToken,
) -> Result<(), String> {
    let payload = &job["payload"];
    let owner = ctx.owner_user_id;
    let run_id = payload["runId"]
        .as_str()
        .ok_or("Automation run identity is missing")?;
    let tenant = job["tenantId"]
        .as_str()
        .ok_or("Automation job tenant is missing")?;
    let prefix = repo_prefix_op(&json!({"owner_id":owner,"tenant":tenant}))
        .map_err(|error| error.message)?;
    let key = format!(
        "{}{run_id}",
        prefix.as_str().ok_or("Invalid automation owner key")?
    );
    if payload["contract"] != "tofu.automation-job/v1"
        || job["userId"] != owner
        || id != format!("automation-run:{:x}", Sha256::digest(key.as_bytes()))
    {
        return Err("Automation job escaped its binding".into());
    }
    let controller = Run {
        ctx,
        claim,
        job,
        id,
        key,
        tenant,
        fence: json!({"jobId":id,"workerId":claim.worker_id,"token":claim.fencing_token}),
    };
    let lookup = json!({
        "user_id":owner,"namespace":namespace("run"),"key":controller.key,"automation_tenant":tenant,
    });
    let mut row = ctx
        .client
        .query("record.get", lookup.as_object(), None, None)
        .map_err(|error| error.message)?;
    let actual = &row["value"];
    if actual["contract"] != "tofu.automation-run/v1"
        || actual["id"] != run_id
        || actual["jobId"] != id
        || actual["ownerId"] != owner
        || actual["tenantId"].as_str().unwrap_or_default() != tenant
        || actual["principal"] != payload["principal"]
        || actual["snapshot"]["steps"].as_array().is_none()
        || actual["steps"].as_object().is_none()
    {
        return Err("Automation run differs from its admitted job".into());
    }
    if controller.complete_if_terminal(actual) {
        return Ok(());
    }
    if actual["actions"].as_object().is_none() {
        return Err("Automation action contracts are missing".into());
    }
    let bound = bind_fence_op(&json!({"run":actual,"fence":controller.fence,"now":now_secs()}))
        .map_err(|error| error.message)?;
    row = controller.advance(&row, bound)?;
    let mut cursor = Value::Null;

    while !ctx.shutdown.load(Ordering::SeqCst)
        && cancel.reason().as_deref() != Some("worker_lease_lost")
    {
        let actual = &row["value"];
        if controller.complete_if_terminal(actual) {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let Some(step) = skill_snapshots::pending_activation(actual) {
            let settled = controller.perform(actual, step, cancel)?;
            row = controller.advance(&row, settled)?;
            continue;
        }
        let progress = if responsibility::has_effect(actual) {
            Some(responsibility::progress(&controller, actual, cancel)?)
        } else if let Some(step) = agent::active_step(actual) {
            Some(agent::progress(&controller, actual, step, cancel)?)
        } else if let Some(step) = flow::active_step(actual) {
            Some(flow::progress(&controller, actual, step, cancel)?)
        } else {
            None
        };
        if let Some(next) = progress {
            if let Some(next) = next.filter(|next| next != actual) {
                row = controller.advance(&row, next)?;
            } else {
                let reply = ctx
                    .client
                    .conversation_watch(cursor, now_unix_ms() + ACTION_WAIT_MS, None)
                    .map_err(|error| error.message)?;
                cursor = reply["cursor"].clone();
                row = ctx
                    .client
                    .query("record.get", lookup.as_object(), None, None)
                    .map_err(|error| error.message)?;
            }
            continue;
        }
        let now = now_secs();
        let prepared = if worker_cancellation_requested(job) && actual["cancelCommand"].is_null() {
            let cancellation =
                request_cancel_op(&json!({"run":actual,"reason":"worker_cancelled","now":now}))
                    .map_err(|error| error.message)?;
            json!({"run":cancellation,"step_id":null})
        } else {
            prepare_step_op(&json!({"run":actual,"fence":controller.fence,"now":now}))
                .map_err(|error| error.message)?
        };
        let step_id = prepared["step_id"].as_str();
        if let Some(step_id) = step_id {
            let action = actual["snapshot"]["steps"]
                .as_array()
                .and_then(|steps| steps.iter().find(|step| step["id"] == step_id))
                .and_then(|step| step["action"].as_str())
                .ok_or("Automation step is absent from the frozen definition")?;
            let supported =
                matches!(
                    action,
                    "task.show_time" | responsibility::ACTION | flow::ACTION | verification::ACTION
                ) || tofu_contracts::automation_agent::ConversationAction::from_name(action)
                    .is_some();
            #[cfg(target_os = "linux")]
            let supported =
                supported || matches!(action, skill_snapshots::CHECK | skill_snapshots::ACTIVATE);
            if !supported {
                return controller.defer(actual);
            }
        }
        let next = prepared["run"].clone();
        if &next != actual {
            row = controller.advance(&row, next)?;
        }
        let Some(step_id) = step_id else {
            if !controller.complete_if_terminal(&row["value"]) {
                controller.defer(&row["value"])?;
            }
            return Ok(());
        };
        if (step_id == responsibility::STEP && responsibility::has_effect(&row["value"]))
            || agent::active_step(&row["value"]) == Some(step_id)
            || flow::active_step(&row["value"]) == Some(step_id)
        {
            continue;
        }
        let settled = controller.perform(&row["value"], step_id, cancel)?;
        row = controller.advance(&row, settled)?;
    }
    Ok(())
}

impl Run<'_> {
    fn query(&self, operation: &str, payload: Value) -> Result<Value, String> {
        self.ctx
            .client
            .query(operation, payload.as_object(), None, None)
            .map_err(|error| format!("{operation}: {}", error.message))
    }

    fn advance(&self, row: &Value, next: Value) -> Result<Value, String> {
        let revision = row["version"]
            .as_u64()
            .ok_or("Automation run revision is missing")?;
        let arguments = json!({
            "user_id":self.ctx.owner_user_id,"tenant_id":self.tenant,"run_key":self.key,
            "run":next,"now_ms":now_unix_ms(),"expected_version":revision,
            "worker_id":self.claim.worker_id,"fencing_token":self.claim.fencing_token,
        });
        let saved = self
            .ctx
            .client
            .command("automation.run.advance", arguments.as_object(), None, None)
            .map_err(|error| error.message)?;
        if saved["version"].as_u64() != revision.checked_add(1) || saved["value"] != next {
            return Err("Automation state transition receipt differs".into());
        }
        Ok(saved)
    }

    fn perform(&self, run: &Value, step_id: &str, cancel: &CancelToken) -> Result<Value, String> {
        let step = run["snapshot"]["steps"]
            .as_array()
            .and_then(|steps| steps.iter().find(|step| step["id"] == step_id))
            .ok_or("Automation step is absent from the frozen definition")?;
        let action = step["action"]
            .as_str()
            .ok_or("Automation action is missing")?;
        let output = match action {
            "task.show_time" => show_task_start_time_op(&json!({
                "arguments":run["steps"][step_id]["arguments"],"event":run["trigger"],
            }))
            .map_err(|error| error.message),
            verification::ACTION => verification::execute(self, run, step_id),
            #[cfg(target_os = "linux")]
            skill_snapshots::CHECK => skill_source::check(self, run, step_id, cancel),
            #[cfg(target_os = "linux")]
            skill_snapshots::ACTIVATE => skill_snapshots::activate(self, run, step_id),
            _ => Err(format!(
                "The resident cannot dispatch automation action {action}"
            )),
        };
        let mut args = json!({"run":run,"step_id":step_id,"fence":self.fence,"now":now_secs()});
        match output {
            Ok(output) => {
                args["output"] = output;
                record_output_op(&args)
            }
            Err(message) => {
                args["error"] = json!({"code":"automation_action_failed","message":message});
                record_failure_op(&args)
            }
        }
        .map_err(|error| error.message)
    }

    fn complete_if_terminal(&self, run: &Value) -> bool {
        let Some(status @ ("succeeded" | "failed" | "cancelled")) = run["status"].as_str() else {
            return false;
        };
        finish_worker_job(&self.ctx.client, self.id, self.claim, status, json!({}));
        true
    }

    fn defer(&self, run: &Value) -> Result<(), String> {
        let deadline = run["deadlineAt"]
            .as_f64()
            .filter(|time| time.is_finite())
            .ok_or("Automation run deadline is missing")?;
        let now = now_unix_ms();
        if deadline * 1000.0 <= now as f64 {
            // Reconciliation requires new durable evidence before another evaluation.
            return Ok(());
        }
        let args = json!({
            "task_id":self.id,"worker_id":self.claim.worker_id,"fencing_token":self.claim.fencing_token,
            "now_ms":now,"available_at_ms":(deadline * 1000.0).ceil() as u64,
            "replay_cursor":self.job["replayCursor"],
            "observed_cancel_sequence":self.job["cancelSequence"],
            "observed_wake_sequence":self.job["wakeSequence"],
        });
        let reply = self
            .ctx
            .client
            .command("worker_job.defer", args.as_object(), None, None)
            .map_err(|error| error.message)?;
        if reply["ok"] != true {
            return Err("Automation wait lost its worker lease".into());
        }
        Ok(())
    }
}

struct TriggerProducer<'a> {
    ctx: &'a ServeContext,
    claim: &'a WorkerClaim,
    id: &'a str,
    tenant: &'a str,
    prefix: String,
}

impl TriggerProducer<'_> {
    fn admit_occurrence(&self, key: &str, row: &Value, event: &Value) -> Result<(), String> {
        let owner = self.ctx.owner_user_id;
        let definition = &row["value"];
        let id = definition["id"]
            .as_str()
            .ok_or("Automation definition identity is missing")?;
        let mut run = new_run_op(&json!({
            "definition_id":id,"definition_version":row["version"],
            "stored":definition,"trigger":event,"now":now_secs(),
        }))
        .map_err(|error| error.message)?;
        let run_id = run["id"]
            .as_str()
            .ok_or("Automation occurrence identity is missing")?;
        let run_key = format!("{}{run_id}", self.prefix);
        run["ownerId"] = json!(owner);
        run["tenantId"] = definition["tenantId"].clone();
        run["jobId"] = json!(format!(
            "automation-run:{:x}",
            Sha256::digest(run_key.as_bytes())
        ));
        run["principal"] = definition["grant"]["principal"].clone();
        let request = json!({
            "user_id":owner,"tenant_id":self.tenant,"run_key":run_key,"run":run,
            "now_ms":now_unix_ms(),"definition_key":key,"definition_revision":row["version"],
            "definition_digest":definition["compiled"]["digest"],
            "producer_fence":{"jobId":self.id,"workerId":self.claim.worker_id,"token":self.claim.fencing_token},
        });
        let receipt = self
            .ctx
            .client
            .command("automation.run.admit", request.as_object(), None, None)
            .map_err(|error| error.message)?;
        if receipt["run"]["value"]["id"] != run["id"] || receipt["job"]["taskId"] != run["jobId"] {
            return Err("Automation occurrence admission receipt differs".into());
        }
        Ok(())
    }
}
