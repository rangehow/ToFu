//! Consume owner-bound orchestration roles with the resident Session.
//! The TofuDB entry and checkpoint receipts decide what may resume after a crash.

use super::*;
use crate::engine::ports::{ProviderRequest, StreamItem};
use crate::engine::storage_v2::{read_all_task_events, HeadlessTaskStore};
use crate::engine::tools::ClientOnlyToolPort;
use crate::engine::types::{EffectClass, ProviderOutcome, ToolRun};
use std::sync::atomic::AtomicU32;
use tofu_contracts::orchestration_role_chain as chain;
use tofu_orchestration::engine_runtime::{
    execution_finish_plan, plan_text_role_chain, plan_text_role_chain_with_tools,
    plan_text_role_flow, role_step_complete, role_step_start, TextRoleChain,
};
use tofu_orchestration::lifecycle::classify_terminal_outcome;
use tofu_orchestration::runtime_state::append_role_context;
use tofu_orchestration::usage_accounting::{accumulate_usage_into, project_child_accounting};

pub(super) const KIND: &str = "orchestration-text-role";
pub(super) const CHAIN_KIND: &str = chain::JOB_KIND;
pub(super) const FIRST_EDGE_KIND: &str = chain::FIRST_EDGE_JOB_KIND;
pub(super) const CHECKLIST_KIND: &str = chain::CHECKLIST_JOB_KIND;
pub(super) const FIRST_EDGE_CHECKLIST_KIND: &str = chain::FIRST_EDGE_CHECKLIST_JOB_KIND;
const CONTRACT: &str = "tofu.orchestration-text-role-job/v1";

pub(super) fn handles_job(kind: &str) -> bool {
    kind == KIND || chain::is_role_chain_job_kind(kind)
}

pub(super) fn execute(ctx: &ServeContext, job: &Value, task_id: &str, claim: &WorkerClaim) {
    if let Err(message) = run(ctx, job, task_id, claim) {
        eprintln!("tofu-engine serve: orchestration role ({task_id}) did not settle: {message}");
    }
}

fn transition_command_id(
    owner_user_id: u64,
    phase: &str,
    run_id: &str,
    index: usize,
    status: &str,
    fencing_token: u64,
) -> String {
    let candidate = format!("{phase}:{run_id}:{index}:{status}:{fencing_token}");
    if candidate.len() <= super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    let inputs = json!([phase, run_id, index, status, fencing_token, owner_user_id]);
    let encoded = serde_json::to_vec(&inputs)
        .unwrap_or_else(|_| format!("{owner_user_id}\0{candidate}").into_bytes());
    let digest = tofu_bytes_util::sha256_hex(&encoded);
    format!("orchestration-text-role:{digest}")
}

fn run(ctx: &ServeContext, job: &Value, task_id: &str, claim: &WorkerClaim) -> Result<(), String> {
    let payload = &job["payload"];
    let chain_identity = chain::task_identity(task_id);
    let job_kind = job["taskKind"].as_str().unwrap_or_default();
    let checklist_role = chain::is_checklist_job_kind(job_kind);
    let first_edge_role = chain::is_first_edge_job_kind(job_kind);
    let (run_id, index, contract) = if let Some((run_id, index)) = chain_identity {
        if payload["stepIndex"] != index || !chain::is_role_chain_job_kind(job_kind) {
            return Err("The worker job does not match its accepted orchestration step".into());
        }
        (run_id, index, chain::JOB_CONTRACT)
    } else {
        let id = task_id
            .strip_prefix("orchestration-role:")
            .filter(|id| !id.is_empty())
            .ok_or("Invalid orchestration task ID")?;
        (id, 0, CONTRACT)
    };
    if job["userId"] != ctx.owner_user_id
        || job["tenantId"] != ""
        || payload["contract"] != contract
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
    let input = run["input"].as_str().ok_or("Missing orchestration input")?;
    let (role_chain, prior) = if chain_identity.is_some() {
        let planned = if checklist_role {
            plan_text_role_chain_with_tools(
                &run["definition"],
                input,
                first_edge_role,
                chain::permits_checklist_tools,
            )
        } else {
            plan_text_role_chain(&run["definition"], input)
        }
        .map_err(|error| format!("Could not recover the accepted role chain: {error:?}"))?;
        if planned.has_branches() != first_edge_role {
            return Err("The accepted role chain topology changed".into());
        }
        let prior = settled_role_outputs(&query, run_id, user, index)?;
        (Some(planned), prior)
    } else {
        (None, Vec::new())
    };
    let mut prior: Vec<_> = prior
        .iter()
        .map(|(node, output)| (node.as_str(), output.as_str()))
        .collect();
    let (node, model_route, messages, input_context, start_event) = match &role_chain {
        Some(chain) => {
            let step = chain
                .next_step(&prior)
                .ok_or("Missing accepted orchestration role step")?;
            (
                step.node.clone(),
                step.model_route.clone(),
                step.messages(),
                step.input_context,
                chain.start_event.clone(),
            )
        }
        None => {
            let plan = plan_text_role_flow(&run["definition"], input).map_err(|error| {
                format!("Could not recover the accepted orchestration role: {error:?}")
            })?;
            let messages = plan.messages();
            (
                plan.node,
                plan.model_route,
                messages,
                plan.input_context,
                plan.start_event,
            )
        }
    };
    let model = model_route["resolved_model"]
        .as_str()
        .ok_or("Missing model route")?;
    let selection = &payload["nodeId"];
    if node["id"] != *selection {
        return Err("The accepted role changed".into());
    }
    let has_tool = checklist_role && node["params"]["tools"] == json!([chain::CHECKLIST_TOOL]);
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
    let step = role_step_start(&node);
    let transition = |phase: &str, status: &str, details: Value, final_text: Option<&str>| {
        let mut update = json!({"run_id":run_id,"user_id":user,"status":status});
        update[phase] = details;
        if let Some(text) = final_text {
            update["final"] = json!(text);
        }
        let command_id =
            transition_command_id(user, phase, run_id, index, status, claim.fencing_token);
        ctx.client
            .command(
                "orchestration.run.update_status",
                update.as_object(),
                Some(&command_id),
                None,
            )
            .map_err(|error| error.code)
    };

    let (cancel, _shutdown_guard) = ctx.linked_shutdown_cancel();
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
        .with_role_progress(run_id, &step, &model_route, checklist_role);

        let cancelled = || worker_is_cancelled(&ctx.client, task_id, claim);
        let accepted_status = if role_chain.is_some() {
            run["status"] == "running" || (index == 0 && run["status"] == "pending")
        } else {
            run["status"] == "pending"
        };
        let snapshot_matches = response["value"]["messages_snapshot"] == json!(messages);
        if cancelled()? {
            settle_without_invocation(&store, "aborted", "The orchestration was stopped.")?;
        } else if role_chain.is_none() && run["status"] == "running" {
            settle_without_invocation(
                &store,
                "error",
                "The worker stopped after entering the model invocation.",
            )?;
        } else if !accepted_status || (!checklist_role && !snapshot_matches) {
            settle_without_invocation(&store, "error", "The accepted model input changed.")?;
        } else {
            let entry = transition(
                "native_text_role_entry",
                "running",
                json!({
                    "task_id":task_id,"worker_claim":claim.to_json(),
                    "events":if index == 0 {
                        vec![start_event, step["step_start_event"].clone()]
                    } else {
                        vec![step["step_start_event"].clone()]
                    },
                }),
                None,
            );
            if cancelled()? {
                settle_without_invocation(&store, "aborted", "The orchestration was stopped.")?;
            } else if entry
                .as_ref()
                .is_ok_and(|receipt| receipt["entered"] == true)
                && !snapshot_matches
            {
                settle_without_invocation(&store, "error", "The accepted model input changed.")?;
            } else if entry?["entered"] == true {
                let messages = parse_checkpoint_messages(&response["value"]["messages_snapshot"])
                    .map_err(|error| error.to_string())?;
                let wire_tools = if has_tool {
                    let module = crate::tools_catalog::tool_catalog::static_module_catalog(
                        chain::CHECKLIST_TOOL,
                    )
                    .map_err(|error| error.to_string())?;
                    let spec = module["TODO_WRITE_TOOL"].clone();
                    if spec["function"]["name"] != chain::CHECKLIST_TOOL {
                        return Err("The checklist tool schema is unavailable".into());
                    }
                    vec![spec]
                } else {
                    Vec::new()
                };
                let attempt = Map::from_iter([("tools".to_owned(), json!(wire_tools))]);
                match build_provider_from_config(ctx, &attempt, model, None, task_id, task_id) {
                    Ok(mut provider) => {
                        provider.retry.max_retries_per_endpoint = 0;
                        provider.retry.max_total_attempts = 1;
                        let provider = FencedRoleProvider {
                            client: &ctx.client,
                            task_id,
                            claim,
                            inner: &provider,
                            last_round: AtomicU32::new(0),
                            more_rounds: has_tool,
                        };
                        let tools: Box<dyn ToolPort + '_> = if has_tool {
                            Box::new(FencedChecklistTool {
                                client: &ctx.client,
                                task_id,
                                claim,
                                production: ProductionToolPort::new(
                                    PathBuf::new(),
                                    user,
                                    task_id,
                                    None,
                                    None,
                                ),
                            })
                        } else {
                            Box::new(ClientOnlyToolPort::text_only(
                                Arc::clone(&ctx.registry),
                                user,
                                task_id,
                            ))
                        };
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
                            tools: tools.as_ref(),
                            store: &store,
                            sink: &DurableOnly,
                            redactor: ctx.redactor.as_ref(),
                            pause: &|_| {},
                        };
                        let runtime = RuntimeOptions {
                            emit_round_usage: true,
                            omit_trace_history: true,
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
                settle_without_invocation(
                    &store,
                    "error",
                    "The worker stopped after entering the model invocation.",
                )?;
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
        &model_route,
        &input_context,
        &step,
        task_id,
        &saved,
        &events,
        engine_status,
        step_status,
    );
    if let Some(chain) = &role_chain {
        let node_id = node["id"]
            .as_str()
            .ok_or("Missing orchestration role node identity")?;
        prior.push((node_id, saved["content"].as_str().unwrap_or_default()));
        return settle_chain(
            chain,
            &prior,
            task_id,
            claim,
            &run,
            &saved,
            &completion,
            &transition,
            &ctx.client,
        );
    }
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

fn settled_role_outputs(
    query: &impl Fn(&str, Value) -> Result<Value, String>,
    run_id: &str,
    user: u64,
    index: usize,
) -> Result<Vec<(String, String)>, String> {
    let mut settled = Vec::new();
    let mut cursor = 0;
    while settled.len() < index {
        let page = query(
            "orchestration.event.page",
            json!({"run_id":run_id,"user_id":user,"cursor":cursor}),
        )?;
        for event in page["events"]
            .as_array()
            .ok_or("Missing orchestration role journal")?
        {
            if event["type"] == "step_complete" && event["status"] == "completed" {
                let node = event["node_id"]
                    .as_str()
                    .ok_or("Missing settled role identity")?;
                let output = event["output"]
                    .as_str()
                    .ok_or("Missing settled role output")?;
                settled.push((node.to_owned(), output.to_owned()));
                if settled.len() == index {
                    return Ok(settled);
                }
            }
        }
        cursor = page["next_cursor"]
            .as_u64()
            .filter(|next| *next > cursor)
            .ok_or("The accepted role's settled prefix is missing")?;
    }
    Ok(settled)
}

#[allow(clippy::too_many_arguments)]
fn settle_chain(
    chain: &TextRoleChain,
    settled: &[(&str, &str)],
    task_id: &str,
    claim: &WorkerClaim,
    run: &Value,
    checkpoint: &Value,
    completion: &Value,
    transition: &impl Fn(&str, &str, Value, Option<&str>) -> Result<Value, String>,
    client: &StorageV2Client,
) -> Result<(), String> {
    let saved_status = checkpoint["status"]
        .as_str()
        .ok_or("Missing role checkpoint status")?;
    let final_text = chain
        .context_after(settled)
        .ok_or("Invalid role chain output prefix")?;
    let settle = |cancelled| {
        let status = if cancelled { "aborted" } else { saved_status };
        let mut details = json!({
            "task_id":task_id,"worker_claim":claim.to_json(),"checkpoint_version":checkpoint["version"],
            "events":[completion["events"][0]],
        });
        if let Some(next) = (status == "done")
            .then(|| chain.next_step(settled))
            .flatten()
        {
            details["next"] = json!({
                "node_id":next.node["id"],"model":next.model_route["resolved_model"],"messages":next.messages(),
            });
        } else {
            let engine_status = match status {
                "done" => "completed",
                "aborted" => "aborted",
                _ => "failed",
            };
            let error = if cancelled {
                json!("The orchestration was stopped.")
            } else {
                checkpoint["error"].clone()
            };
            let outcome = classify_terminal_outcome(
                engine_status,
                error.as_str().unwrap_or_default(),
                "",
                "",
                None,
                &[],
                &[],
            );
            let elapsed = checkpoint["completed_at"]
                .as_u64()
                .unwrap_or_default()
                .saturating_sub(run["created_at"].as_u64().unwrap_or_default())
                as f64
                / 1000.0;
            let finish = execution_finish_plan(
                &outcome.as_dict(),
                settled.len() as i64,
                elapsed,
                &final_text,
                &error,
            );
            details["events"]
                .as_array_mut()
                .expect("settlement events")
                .push(finish["flow_complete_event"].clone());
        }
        transition(
            "native_text_role_finish",
            status,
            details,
            Some(&final_text),
        )
    };
    let mut outcome = settle(worker_is_cancelled(client, task_id, claim)?)?;
    if outcome["cancelled"] == true {
        outcome = settle(true)?;
    }
    if outcome["settled"] != true {
        return Err(
            "The storage authority did not acknowledge orchestration step settlement".into(),
        );
    }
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

/// Each Session round can enter the provider once under the accepted worker lease.
/// Replacement workers settle entered roles instead of reopening their Session.
struct FencedRoleProvider<'a> {
    client: &'a StorageV2Client,
    task_id: &'a str,
    claim: &'a WorkerClaim,
    inner: &'a dyn ProviderPort,
    last_round: AtomicU32,
    more_rounds: bool,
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
        if request.round == 0
            || (!self.more_rounds && request.round != 1)
            || self
                .last_round
                .compare_exchange(
                    request.round - 1,
                    request.round,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
        {
            return ProviderOutcome::Internal {
                detail: "The orchestration role already used its model entry.".into(),
            };
        }
        self.inner.stream(request, on_item, cancel)
    }
}

/// The authored checklist scope is task-local. The shared Session durably
/// records its effect intent before calling this existing production tool.
struct FencedChecklistTool<'a> {
    client: &'a StorageV2Client,
    task_id: &'a str,
    claim: &'a WorkerClaim,
    production: ProductionToolPort,
}

impl ToolPort for FencedChecklistTool<'_> {
    fn effect_class(&self, name: &str) -> EffectClass {
        if name == chain::CHECKLIST_TOOL {
            self.production.effect_class(name)
        } else {
            EffectClass::ReadOnly
        }
    }

    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        if call.name != chain::CHECKLIST_TOOL {
            return ToolRun::RefusedBeforeEntry {
                reason: "Tool is outside the accepted role checklist scope.".into(),
            };
        }
        match worker_is_cancelled(self.client, self.task_id, self.claim) {
            Ok(true) => {
                cancel.cancel("orchestration_stopped");
                ToolRun::Cancelled { entered: false }
            }
            Ok(false) => self.production.run(call, cancel),
            Err(reason) => ToolRun::RefusedBeforeEntry { reason },
        }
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
    model_route: &Value,
    input_context: &str,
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
        model_route["resolved_model"].as_str().unwrap_or_default(),
        Some(model_route),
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
    let final_text = append_role_context(input_context, role, output);
    let finish =
        execution_finish_plan(&outcome.as_dict(), 1, elapsed, &final_text, &saved["error"]);
    json!({"final":final_text,"events":[completed,finish["flow_complete_event"]]})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_command_id_preserves_short_and_hashes_oversized_or_control() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(
            super::super::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES,
            limit
        );

        let short = transition_command_id(7, "native_text_role_entry", "run-1", 0, "running", 3);
        assert_eq!(short, "native_text_role_entry:run-1:0:running:3");

        // Exact 200-byte candidate stays legacy.
        let fixed = "p::0:s:1".len();
        let exact_run = "r".repeat(limit - fixed);
        let exact = transition_command_id(7, "p", &exact_run, 0, "s", 1);
        assert_eq!(exact.len(), limit);
        assert_eq!(exact, format!("p:{exact_run}:0:s:1"));

        // 201-byte, multi-byte UTF-8, and ASCII control inputs hash cleanly.
        let over_run = "r".repeat(limit - fixed + 1);
        let utf8_run = "测".repeat(70);
        for run_id in [
            over_run.as_str(),
            utf8_run.as_str(),
            "run\r1",
            "run\n1",
            "run\x001",
            "run\x7f1",
        ] {
            let id = transition_command_id(7, "p", run_id, 2, "running", 9);
            assert_eq!(id, transition_command_id(7, "p", run_id, 2, "running", 9));
            let expected_digest = tofu_bytes_util::sha256_hex(
                &serde_json::to_vec(&json!(["p", run_id, 2usize, "running", 9u64, 7u64])).unwrap(),
            );
            assert_eq!(id, format!("orchestration-text-role:{expected_digest}"));
            assert!(id.len() <= limit);
            assert!(!id.bytes().any(|b| b.is_ascii_control()));
            assert!(tofu_db::receipt::command_receipt_key(&id).is_ok());

            // Distinct across owner, phase, index, status, fencing_token.
            assert_ne!(id, transition_command_id(8, "p", run_id, 2, "running", 9));
            assert_ne!(id, transition_command_id(7, "q", run_id, 2, "running", 9));
            assert_ne!(id, transition_command_id(7, "p", run_id, 3, "running", 9));
            assert_ne!(id, transition_command_id(7, "p", run_id, 2, "done", 9));
            assert_ne!(id, transition_command_id(7, "p", run_id, 2, "running", 10));
        }
    }
}
