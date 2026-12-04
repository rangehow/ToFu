//! Consume owner-bound single-role orchestration jobs with the resident Session.
//! The TofuDB entry and checkpoint receipts decide what may resume after a crash.

use super::*;
use crate::engine::ports::{ProviderRequest, StreamItem};
use crate::engine::storage_v2::{read_all_task_events, HeadlessTaskStore};
use crate::engine::tools::ClientOnlyToolPort;
use crate::engine::types::ProviderOutcome;
use tofu_orchestration::engine_runtime::{
    execution_finish_plan, plan_text_role_flow, role_step_complete, role_step_start, TextRoleFlow,
};
use tofu_orchestration::lifecycle::classify_terminal_outcome;
use tofu_orchestration::runtime_state::append_role_context;
use tofu_orchestration::usage_accounting::{accumulate_usage_into, project_child_accounting};

pub(super) const KIND: &str = "orchestration-text-role";
const CONTRACT: &str = "tofu.orchestration-text-role-job/v1";

pub(super) fn execute(ctx: &ServeContext, job: &Value, task_id: &str, claim: &WorkerClaim) {
    if let Err(message) = run(ctx, job, task_id, claim) {
        eprintln!("tofu-engine serve: orchestration role ({task_id}) did not settle: {message}");
    }
}

fn run(ctx: &ServeContext, job: &Value, task_id: &str, claim: &WorkerClaim) -> Result<(), String> {
    let payload = &job["payload"];
    let run_id = task_id
        .strip_prefix("orchestration-role:")
        .filter(|id| !id.is_empty())
        .ok_or("Invalid orchestration task ID")?;
    if job["userId"] != ctx.owner_user_id
        || job["tenantId"] != ""
        || payload["contract"] != CONTRACT
        || payload["runId"] != run_id
        || payload["checkpointVersion"] != 1
    {
        return Err("The worker job does not match its accepted orchestration".into());
    }
    let query = |operation: &str, request: Value| {
        ctx.client
            .query(operation, request.as_object(), None, None)
            .map_err(|error| error.code)
    };
    let user = ctx.owner_user_id;
    let run = query(
        "orchestration.run.get",
        json!({"user_id": user, "run_id": run_id}),
    )?;
    let plan = plan_text_role_flow(
        &run["definition"],
        run["input"].as_str().ok_or("Missing orchestration input")?,
    )
    .map_err(|error| format!("Could not recover the accepted orchestration role: {error:?}"))?;
    let model = plan.model_route["resolved_model"]
        .as_str()
        .ok_or("Missing model route")?;
    let selection = &payload["nodeId"];
    if plan.node["id"] != *selection {
        return Err("The accepted role changed".into());
    }
    let get_checkpoint = || {
        query(
            "task_results.replay_get",
            json!({"key":task_id,"user_id":user,"include_terminal_payload":true,"include_metadata":true}),
        )
    };
    let mut saved = get_checkpoint()?;
    if saved["metadata"]["orchestrationTextRole"]["runId"] != run_id
        || saved["metadata"]["orchestrationTextRole"]["nodeId"] != *selection
        || saved["metadata"]["model"] != model
    {
        return Err("The accepted checkpoint does not match the orchestration role".into());
    }
    let step = role_step_start(&plan.node);
    let transition = |phase: &str, status: &str, details: Value, final_text: Option<&str>| {
        let mut update = json!({"run_id":run_id,"user_id":user,"status":status});
        update[phase] = details;
        if let Some(text) = final_text {
            update["final"] = json!(text);
        }
        let command_id = format!("{phase}:{run_id}:{}", claim.fencing_token);
        ctx.client
            .command(
                "orchestration.run.update_status",
                update.as_object(),
                Some(&command_id),
                None,
            )
            .map_err(|error| error.code)
    };

    let cancel = CancelToken::new();
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        task_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );
    if saved["status"] == "running" {
        let response = query(
            "record.get",
            json!({"namespace":"task_results","key":task_id}),
        )?;
        let bounds = query("event.bounds", json!({"task_id":task_id}))?;
        let version = saved["version"]
            .as_u64()
            .ok_or("Missing role checkpoint version")?;
        if response["version"] != version {
            return Err("The role checkpoint changed".into());
        }
        let store = HeadlessTaskStore::new(
            Arc::clone(&ctx.client),
            user,
            task_id,
            response["value"].clone(),
            version,
        )
        .and_then(|store| {
            store.with_worker_claim(
                claim.clone(),
                bounds["next_cursor"].as_u64().unwrap_or_default(),
            )
        })
        .map_err(|error| error.code)?
        .with_role_progress(run_id, &step, &plan.model_route);

        let cancelled = || worker_is_cancelled(&ctx.client, task_id, claim);
        if cancelled()? {
            settle_without_invocation(&store, "aborted", "The orchestration was stopped.")?;
        } else if run["status"] == "running" {
            settle_without_invocation(
                &store,
                "error",
                "The worker stopped after entering the model invocation.",
            )?;
        } else if run["status"] != "pending"
            || response["value"]["messages_snapshot"] != json!(plan.messages())
        {
            settle_without_invocation(&store, "error", "The accepted model input changed.")?;
        } else {
            let entry = transition(
                "native_text_role_entry",
                "running",
                json!({
                    "task_id":task_id,"worker_claim":claim.to_json(),
                    "events":[plan.start_event,step["step_start_event"]],
                }),
                None,
            );
            if cancelled()? {
                settle_without_invocation(&store, "aborted", "The orchestration was stopped.")?;
            } else if entry?["entered"] == true {
                let messages = parse_checkpoint_messages(&response["value"]["messages_snapshot"])
                    .map_err(|error| error.to_string())?;
                let attempt = Map::from_iter([("tools".to_owned(), json!([]))]);
                match build_provider_from_config(ctx, &attempt, model, None, task_id, task_id) {
                    Ok(mut provider) => {
                        provider.retry.max_retries_per_endpoint = 0;
                        provider.retry.max_total_attempts = 1;
                        let provider = FencedRoleProvider {
                            client: &ctx.client,
                            task_id,
                            claim,
                            inner: &provider,
                            attempted: AtomicBool::new(false),
                        };
                        let tools =
                            ClientOnlyToolPort::text_only(Arc::clone(&ctx.registry), user, task_id);
                        let config = SessionConfig {
                            task_id: task_id.into(),
                            attempt_id: task_id.into(),
                            turn_id: task_id.into(),
                            owner_user_id: user,
                            primary_model: model.into(),
                            fallback_model: None,
                            resumed_accepted_model: None,
                            auto_turn_retry_max: 0,
                        };
                        let ports = Ports {
                            provider: &provider,
                            tools: &tools,
                            store: &store,
                            sink: &DurableOnly,
                            redactor: ctx.redactor.as_ref(),
                            pause: &|_| {},
                        };
                        let runtime = RuntimeOptions {
                            emit_round_usage: true,
                            ..Default::default()
                        };
                        let outcome = run_with_runtime(
                            &config,
                            messages,
                            String::new(),
                            &ports,
                            &runtime,
                            &cancel,
                        );
                        if !outcome.terminal_committed && cancelled()? {
                            settle_without_invocation(
                                &store,
                                "aborted",
                                "The orchestration was stopped.",
                            )?;
                        } else if !outcome.terminal_committed {
                            return Err(outcome.settlement_error.map_or_else(
                                || "The role terminal did not commit".into(),
                                |error| error.code,
                            ));
                        }
                    }
                    Err(_) => settle_without_invocation(
                        &store,
                        "error",
                        "The owner's model route is unavailable.",
                    )?,
                }
            } else {
                return Err("The storage authority did not acknowledge role entry".into());
            }
        }
        saved = get_checkpoint()?;
    }

    let (engine_status, step_status, job_status) = match saved["status"].as_str() {
        Some("done") => ("completed", "completed", "succeeded"),
        Some("aborted") => ("aborted", "cancelled", "cancelled"),
        Some("error") => ("failed", "failed", "failed"),
        _ => return Err("The role has no terminal checkpoint".into()),
    };
    let status = saved["status"].as_str().unwrap_or_default();
    let events = read_all_task_events(&ctx.client, task_id).map_err(|error| error.code)?;
    let completion = finish_events(
        &plan,
        &step,
        task_id,
        &saved,
        &events,
        engine_status,
        step_status,
    );
    let outcome = transition(
        "native_text_role_finish",
        status,
        json!({
            "task_id":task_id,"worker_claim":claim.to_json(),"checkpoint_version":saved["version"],
            "events":completion["events"],
        }),
        completion["final"].as_str(),
    )?;
    if outcome["settled"] != true {
        return Err("The storage authority did not acknowledge the settled run".into());
    }
    let job_error = if saved["error"].is_null() {
        json!({})
    } else {
        json!({"detail": saved["error"]})
    };
    finish_worker_job(&ctx.client, task_id, claim, job_status, job_error)
        .ok_or_else(|| "The storage authority did not acknowledge the settled job".to_owned())?;
    Ok(())
}

fn worker_is_cancelled(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
) -> Result<bool, String> {
    let state = verify_worker_claim_state(client, task_id, claim, now_unix_ms())
        .map_err(|error| error.code)?;
    if state["ok"] != true {
        return Err("The role worker lease is no longer current".into());
    }
    Ok(worker_cancellation_requested(&state))
}

/// The durable entry authorizes one send. Session retries and empty responses
/// cannot authorize another provider effect, even before the next heartbeat.
struct FencedRoleProvider<'a> {
    client: &'a StorageV2Client,
    task_id: &'a str,
    claim: &'a WorkerClaim,
    inner: &'a dyn ProviderPort,
    attempted: AtomicBool,
}

impl ProviderPort for FencedRoleProvider<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match worker_is_cancelled(self.client, self.task_id, self.claim) {
            Ok(true) => {
                cancel.cancel("orchestration_stopped");
                return ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                };
            }
            Ok(false) => {}
            Err(detail) => return ProviderOutcome::Internal { detail },
        }
        if self.attempted.swap(true, Ordering::AcqRel) || request.round != 1 {
            return ProviderOutcome::Internal {
                detail: "The orchestration role already used its model entry.".into(),
            };
        }
        self.inner.stream(request, on_item, cancel)
    }
}

struct DurableOnly;

impl EventSink for DurableOnly {
    fn publish(&self, _: &Value) {}
}

fn settle_without_invocation(
    store: &HeadlessTaskStore,
    status: &str,
    error: &str,
) -> Result<(), String> {
    store
        .settle_terminal(
            &json!({"type":status,"finishReason":status,"error":error}),
            &json!({"status":status,"content":""}),
        )
        .map_err(|error| error.code)
}

fn finish_events(
    plan: &TextRoleFlow,
    step: &Value,
    task_id: &str,
    saved: &Value,
    events: &[Value],
    engine_status: &str,
    step_status: &str,
) -> Value {
    let mut api_rounds = Vec::new();
    let mut usage = Map::new();
    for event in events
        .iter()
        .map(|row| &row["event"])
        .filter(|event| event["type"] == "round_usage")
    {
        let mut round = json!({
            "round":event["roundNum"],"model":event["model"],"tag":event["tag"],"usage":event["usage"],
        });
        if let Some(estimate) = event["usage"]["estimated_cost_usd"]
            .as_f64()
            .filter(|amount| *amount > 0.0)
        {
            round["cost"] = json!({"costUsd":estimate,"pricingSource":"estimated"});
        }
        api_rounds.push(round);
        accumulate_usage_into(&mut usage, &event["usage"]);
    }
    let accounting =
        project_child_accounting(&json!({"usage":usage,"apiRounds":api_rounds}), task_id);
    let output = saved["content"].as_str().unwrap_or_default();
    let error = saved["error"].as_str().unwrap_or_default();
    let role = step["role"].as_str().unwrap_or("general");
    let completed = role_step_complete(
        &step["node_id"],
        role,
        &step["emits"],
        output,
        step_status,
        error,
        "",
        plan.model_route["resolved_model"]
            .as_str()
            .unwrap_or_default(),
        Some(&plan.model_route),
        &[],
        Some(&accounting),
        0,
        0,
        &[],
    );
    let outcome = classify_terminal_outcome(engine_status, error, "", "", None, &[], &[]);
    let elapsed = saved["completed_at"]
        .as_u64()
        .unwrap_or_default()
        .saturating_sub(saved["created_at"].as_u64().unwrap_or_default()) as f64
        / 1000.0;
    let final_text = append_role_context(&plan.input_context, role, output);
    let finish =
        execution_finish_plan(&outcome.as_dict(), 1, elapsed, &final_text, &saved["error"]);
    json!({"final":final_text,"events":[completed,finish["flow_complete_event"]]})
}
