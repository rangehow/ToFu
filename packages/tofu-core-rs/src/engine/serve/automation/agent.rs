//! Execute a frozen Agent or condition step through the resident Turn worker.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::{ProviderRequest, StreamItem};
use crate::engine::types::{Message, ProviderOutcome};
use serde::Deserialize;
use std::sync::atomic::{AtomicU32, AtomicU64};
use tofu_contracts::automation_agent::{
    activated_skill_output, child_principal, AgentBudget, AttemptBinding, AttemptIds,
    ConversationAction, QueueClaim, ATTEMPT_FIELD, BUDGET_FIELD, QUEUE_FIELD,
};
use tofu_contracts::conversation_dispatch::protected;
use tofu_contracts::project_dispatch::result_revision;

pub(super) fn active_step(run: &Value) -> Option<&str> {
    run["snapshot"]["steps"]
        .as_array()?
        .iter()
        .find_map(|step| {
            let id = step["id"].as_str()?;
            (ConversationAction::from_name(step["action"].as_str()?).is_some()
                && matches!(
                    run["steps"][id]["status"].as_str(),
                    Some("dispatching" | "waiting_agent" | "reconciliation_required")
                ))
            .then_some(id)
        })
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn progress(
    controller: &Run<'_>,
    run: &Value,
    step: &str,
    cancel: &CancelToken,
) -> Result<Option<Value>, String> {
    let now = now_secs();
    let expired = run["deadlineAt"]
        .as_f64()
        .is_some_and(|deadline| now >= deadline);
    let withdrawn = expired || run["status"] == "cancelling" || cancel.is_cancelled();
    if withdrawn && run["status"] != "cancelling" {
        let reason = if expired {
            "deadline_exceeded"
        } else {
            "worker_cancelled"
        };
        return request_cancel_op(&json!({"run":run,"reason":reason,"now":now}))
            .map(Some)
            .map_err(|error| error.message);
    }
    let state = &run["steps"][step];
    let args = &state["arguments"];
    let owner = controller.ctx.owner_user_id;
    let action =
        ConversationAction::from_step(run, step).ok_or("Unknown automation Agent action")?;
    let create = action.creates_conversation(args);
    let binding = AttemptBinding::from_step(&controller.key, run, step, digest)
        .ok_or("Automation Agent binding is malformed")?;
    let conversation = &binding.conversation_id;
    let ids = binding.attempt_ids(digest);
    let attempt_query = json!({
        "user_id":owner,"attempt_id":ids.attempt,"include_execution_config":true,
    });
    let mut attempt = controller.query("turn.attempt.get", attempt_query.clone())?;
    let change = |output: Value| {
        if state["output"] == output {
            return Ok(None);
        }
        record_output_op(&json!({
            "run":run,"step_id":step,"fence":controller.fence,"now":now,"output":output,
        }))
        .map(Some)
        .map_err(|error| error.message)
    };
    let fail = |code: &str, message: &str| {
        record_failure_op(&json!({
            "run":run,"step_id":step,"fence":controller.fence,"now":now,
            "error":{"code":code,"message":message},
        }))
        .map(Some)
        .map_err(|error| error.message)
    };
    if attempt.is_null() {
        if withdrawn {
            return fail(
                "agent_cancelled_before_entry",
                "The automation Agent was withdrawn before entry",
            );
        }
        if !binding.target_mcp_ids.is_empty() && !controller.tenant.is_empty() {
            return fail(
                "agent_dependencies_unavailable",
                "The selected MCP settings are unavailable in this automation scope",
            );
        }
        if binding.skill_snapshot_id.as_ref().is_some_and(|snapshot| {
            !cfg!(target_os = "linux") || activated_skill_output(run, step, snapshot).is_none()
        }) {
            return fail(
                "agent_skill_snapshot_unavailable",
                "The requested skill snapshot requires a completed activation in this Agent's dependency chain",
            );
        }
        let conversation_state = if create {
            Value::Null
        } else {
            let reply = controller.ctx.client.query(
                "conversation.get",
                json!({"user_id":owner,"conv_id":conversation,"derive_messages":false}).as_object(),
                None,
                None,
            );
            match reply {
                Ok(reply) if !reply.is_null() => reply,
                Ok(_) => {
                    return fail(
                        "agent_conversation_unavailable",
                        "The selected conversation is unavailable",
                    )
                }
                Err(error) if error.code == "database_not_found" => {
                    return fail(
                        "agent_conversation_unavailable",
                        "The selected conversation is unavailable",
                    );
                }
                Err(error) => return Err(error.message),
            }
        };
        let settings = conversation_state
            .get("settings")
            .or_else(|| conversation_state["metadata"].get("settings"))
            .and_then(Value::as_object);
        if settings.is_some_and(|settings| protected(conversation, settings))
            || conversation_state["metadata"]
                .as_object()
                .is_some_and(|metadata| protected(conversation, metadata))
        {
            return fail(
                "agent_conversation_owned_elsewhere",
                "The conversation requires its declared execution owner",
            );
        }
        if !create && conversation_state["metadata"]["rev"].as_u64().is_none() {
            return fail(
                "agent_conversation_unavailable",
                "The selected conversation has no verified revision",
            );
        }
        let claim = QueueClaim {
            worker_id: controller.claim.worker_id.clone(),
            fencing_token: controller.claim.fencing_token,
        };
        let principal = child_principal(run, owner, controller.tenant)
            .ok_or("Automation Agent principal is malformed")?;
        let model = settings
            .and_then(|settings| settings.get("model"))
            .and_then(Value::as_str)
            .filter(|model| !model.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                use tofu_core_utils::server_config::{default_conversation_model, read_saved};
                default_conversation_model(&read_saved(&controller.ctx.data_root.join("config")))
            });
        if model.is_empty() {
            return fail(
                "agent_model_unavailable",
                "The automation requires a configured conversation model",
            );
        }
        let objective = action
            .objective(args)
            .ok_or("Automation Agent objective is missing")?;
        let budget = match remaining_budget(controller, run) {
            Ok(budget) if budget.tokens > 0 => budget,
            _ => {
                return fail(
                    "agent_budget_unavailable",
                    "The automation has no confirmed remaining token allowance",
                )
            }
        };
        let payload = json!({
            "user_id":owner,"conversation_id":conversation,"command_id":ids.attempt,
            "input_actor":"virtual_user","input_projection":{"role":"user","content":objective},
            "require_new_conversation":create,"require_lane_idle":true,"reject_if_human_queued":true,
            "expected_conversation_revision":conversation_state["metadata"]["rev"],
            "conversation_defaults":{"allowCreate":create,"title":"Automation","settings":{"model":model}},
            "dispatch_mode":tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,"dispatch_worker":true,"dispatch_principal":principal,
            "config":{"model":model,"tools":[],"streamingToolExec":false,"autoTurnRetryMax":0,
                (ATTEMPT_FIELD):binding,(BUDGET_FIELD):budget},
            (QUEUE_FIELD):claim,
        });
        match controller
            .ctx
            .client
            .command("turn.create_pair", payload.as_object(), None, None)
        {
            Ok(saved) if saved["aborted"] == true => {
                return fail(
                    "agent_conversation_stopped",
                    "The conversation stopped before Agent entry",
                );
            }
            Ok(saved) if saved["attempt"]["attemptId"] == ids.attempt => {}
            Ok(_) => return Err("Automation Agent birth returned a different Attempt".into()),
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "database_conflict"
                        | "turn_in_progress"
                        | "turn_lane_advanced"
                        | "turn_superseded_by_human"
                ) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error.message),
        }
        attempt = controller.query("turn.attempt.get", attempt_query)?;
    }
    let child = observe_child(controller, &binding, &ids, &attempt, withdrawn)?;
    if action == ConversationAction::Condition {
        return match child {
            Child::Completed(turn) => match ConditionDecision::from_turn(&turn) {
                Some(decision) => change(json!({
                    "matches":decision.matches,"reason":decision.reason,
                    "evidenceRefs":[turn_ref(&ids, &turn)?],
                })),
                None => fail(
                    "condition_agent_invalid_output",
                    "The condition requires one JSON decision with a boolean and a reason",
                ),
            },
            Child::Failed | Child::Cancelled => fail(
                "condition_agent_incomplete",
                "The condition evaluator did not complete",
            ),
            Child::Queued | Child::Running => Ok(None),
        };
    }
    let mut output = json!({
        "conversationId":conversation,"turnId":ids.output_turn,"attemptId":ids.attempt,
        "taskId":format!("conversation-attempt:{}", ids.attempt),
    });
    let status = match child {
        Child::Completed(turn) => {
            output["resultRef"] = json!(turn_ref(&ids, &turn)?);
            "done"
        }
        Child::Queued => "queued",
        Child::Running => "running",
        Child::Failed => "failed",
        Child::Cancelled => "cancelled",
    };
    output["status"] = json!(status);
    change(output)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConditionDecision {
    matches: bool,
    reason: String,
}

impl ConditionDecision {
    fn from_turn(turn: &Value) -> Option<Self> {
        let decision: Self = serde_json::from_str(turn["projection"]["content"].as_str()?).ok()?;
        (!decision.reason.trim().is_empty() && decision.reason.chars().count() <= 4000)
            .then_some(decision)
    }
}

fn turn_ref(ids: &AttemptIds, turn: &Value) -> Result<String, String> {
    let revision = result_revision(turn).ok_or("Automation Agent result revision is missing")?;
    Ok(format!("turn:{}:{revision}", ids.output_turn))
}

fn completed_turn(
    controller: &Run<'_>,
    binding: &AttemptBinding,
    ids: &AttemptIds,
) -> Result<Value, String> {
    let turn = read_turn_record(
        &controller.ctx.client,
        controller.ctx.owner_user_id,
        &binding.conversation_id,
        &ids.output_turn,
    )
    .map_err(|error| error.message)?;
    if turn["currentAttemptId"] != ids.attempt || turn["status"] != "completed" {
        return Err("Automation Agent result no longer matches its completed Turn".into());
    }
    Ok(turn)
}

pub(super) fn verified_result_scope(
    controller: &Run<'_>,
    run: &Value,
    step: &str,
    reference: &str,
) -> Result<super::verification::ResultScope, String> {
    let binding = AttemptBinding::from_step(&controller.key, run, step, digest)
        .ok_or("The automation result has no owned Agent binding")?;
    let ids = binding.attempt_ids(digest);
    let turn = completed_turn(controller, &binding, &ids)?;
    if turn_ref(&ids, &turn)? != reference {
        return Err("The automation output changed before verification".into());
    }
    Ok(super::verification::ResultScope {
        conversation: binding.conversation_id,
        task: format!("conversation-attempt:{}", ids.attempt),
        attempt: ids.attempt,
        mcp_servers: binding.target_mcp_ids,
    })
}

fn remaining_budget(controller: &Run<'_>, run: &Value) -> Result<AgentBudget, String> {
    let mut tokens = run["snapshot"]["policy"]["maxModelTokens"]
        .as_u64()
        .ok_or("Automation model allowance is missing")?;
    for step in run["snapshot"]["steps"]
        .as_array()
        .ok_or("Automation steps missing")?
    {
        let id = step["id"]
            .as_str()
            .ok_or("Automation step identity missing")?;
        let state = &run["steps"][id];
        let Some(action) = step["action"]
            .as_str()
            .and_then(ConversationAction::from_name)
        else {
            continue;
        };
        if state["status"] != "succeeded" {
            continue;
        }
        let binding = AttemptBinding::from_step(&controller.key, run, id, digest)
            .ok_or("Previous automation Agent binding is unavailable")?;
        let ids = binding.attempt_ids(digest);
        let result = completed_turn(controller, &binding, &ids)?;
        let reference = turn_ref(&ids, &result)?;
        let child = &state["output"];
        let same_result = match action {
            ConversationAction::Agent => child["resultRef"] == reference,
            ConversationAction::Condition => child["evidenceRefs"] == json!([reference]),
        };
        if !same_result {
            return Err("Previous automation Agent usage is unavailable".into());
        }
        let used = result["settlement"]["usage"]["totalTokens"]
            .as_u64()
            .ok_or("Previous automation Agent usage is unavailable")?;
        tokens = tokens.saturating_sub(used);
    }
    let deadline = run["deadlineAt"]
        .as_f64()
        .ok_or("Automation deadline is missing")?;
    Ok(AgentBudget {
        tokens,
        deadline_ms: (deadline * 1000.0).floor() as u64,
    })
}

pub(in crate::engine::serve) fn load_skill_material(
    ctx: &ServeContext,
    job: &Value,
    config: &Value,
    budget: AgentBudget,
) -> Result<Option<Message>, String> {
    let binding: AttemptBinding = serde_json::from_value(config[ATTEMPT_FIELD].clone())
        .map_err(|_| "The Agent Attempt binding is invalid")?;
    let Some(snapshot) = &binding.skill_snapshot_id else {
        return Ok(None);
    };
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (ctx, job, budget, snapshot);
        Err("The frozen skill artifact store is unavailable on this platform".into())
    }
    #[cfg(target_os = "linux")]
    {
        let owner = ctx.owner_user_id;
        let tenant = job["tenantId"]
            .as_str()
            .ok_or("The Agent job tenant is missing")?;
        let request = json!({
            "user_id":owner,"namespace":namespace("run"),"key":binding.run_key,"automation_tenant":tenant,
        });
        let row = ctx
            .client
            .query("record.get", request.as_object(), None, None)
            .map_err(|error| error.message)?;
        let run = &row["value"];
        let ids = binding.attempt_ids(digest);
        if run["contract"] != "tofu.automation-run/v1"
            || run["ownerId"] != owner
            || run["tenantId"].as_str().unwrap_or_default() != tenant
            || !run["cancelCommand"].is_null()
            || now_unix_ms() >= budget.deadline_ms
            || !budget.admitted_by(run)
            || job["payload"]["attemptId"] != ids.attempt
            || job["payload"]["conversationId"] != binding.conversation_id
            || AttemptBinding::from_step(&binding.run_key, run, &binding.step_id, digest).as_ref()
                != Some(&binding)
        {
            return Err("The frozen skill snapshot no longer belongs to this Agent Attempt".into());
        }
        let content = super::skill_snapshots::agent_material(
            ctx,
            run,
            tenant,
            &binding,
            snapshot,
            budget.tokens,
        )?;
        Ok(Some(Message::text(
            crate::engine::types::Role::System,
            content,
        )))
    }
}

pub(in crate::engine::serve) struct AgentProvider<'a> {
    inner: &'a ResidentStreamingProvider,
    budget: AgentBudget,
    mcp: Option<&'a super::McpReadScope>,
    last_round: AtomicU32,
    tokens: AtomicU64,
}

impl<'a> AgentProvider<'a> {
    pub(in crate::engine::serve) fn new(
        inner: &'a ResidentStreamingProvider,
        budget: AgentBudget,
        mcp: Option<&'a super::McpReadScope>,
    ) -> Self {
        Self {
            inner,
            budget,
            mcp,
            last_round: AtomicU32::new(0),
            tokens: AtomicU64::new(budget.tokens),
        }
    }
}

impl ProviderPort for AgentProvider<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if request.round == 0
            || (self.mcp.is_none() && request.round != 1)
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
                detail: "The automation Agent has already entered its model exchange".into(),
            };
        }
        if cancel.is_cancelled() || now_unix_ms() >= self.budget.deadline_ms {
            return ProviderOutcome::Cancelled {
                partial_text: String::new(),
            };
        }
        if request
            .messages
            .iter()
            .any(|message| !message.images.is_empty() || !message.videos.is_empty())
        {
            return ProviderOutcome::Internal {
                detail: "The automation Agent requires a metered text conversation".into(),
            };
        }
        let framing =
            estimate_messages_tokens(&[Message::text(crate::engine::types::Role::User, "")]);
        let schemas = self.inner.tools.as_ref().map_or(0, |tools| {
            serde_json::to_vec(tools)
                .expect("MCP schema is a JSON value")
                .len() as u64
        });
        let input = request.messages.iter().fold(schemas, |total, message| {
            let calls = message
                .tool_calls
                .iter()
                .map(|call| call.id.len() + call.name.len() + call.arguments.len())
                .sum::<usize>();
            let characters = message.content.len()
                + calls
                + message.tool_call_id.as_ref().map_or(0, String::len);
            total
                .saturating_add(characters as u64)
                .saturating_add(framing)
        });
        let tokens = self.tokens.load(Ordering::Acquire);
        let output = tokens.saturating_sub(input);
        if output == 0 {
            return ProviderOutcome::Internal {
                detail: "The automation Agent input exceeds its token allowance".into(),
            };
        }
        let permits = |name: &str| self.mcp.is_some_and(|scope| scope.permits(name));
        let result = super::mcp_reads::before_deadline(self.budget.deadline_ms, cancel, || {
            self.inner.stream_metered_chat_with_cap(
                    request,
                    &mut |item| {
                        if !matches!(&item, StreamItem::ToolCall(call) if !permits(call.name.as_str())) {
                            on_item(item);
                        }
                    },
                    cancel,
                    output,
                ).0
        }).unwrap_or_else(|| ProviderOutcome::Cancelled { partial_text: String::new() });
        if let ProviderOutcome::Completed {
            usage, tool_calls, ..
        } = &result
        {
            let valid = usage["total_tokens"].as_u64().is_some_and(|used| {
                used > 0
                    && used <= tokens
                    && (used < tokens || tool_calls.is_empty())
                    && tool_calls.iter().all(|call| permits(call.name.as_str()))
                    && self
                        .tokens
                        .compare_exchange(
                            tokens,
                            tokens - used,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
            });
            if !valid {
                return ProviderOutcome::Internal {
                    detail:
                        "The automation Agent returned unauthorized tools or unconfirmed token use"
                            .into(),
                };
            }
        }
        result
    }
}

enum Child {
    Queued,
    Running,
    Completed(Value),
    Failed,
    Cancelled,
}

fn observe_child(
    controller: &Run<'_>,
    binding: &AttemptBinding,
    ids: &AttemptIds,
    attempt: &Value,
    withdrawn: bool,
) -> Result<Child, String> {
    let owner = controller.ctx.owner_user_id;
    let task = format!("conversation-attempt:{}", ids.attempt);
    if attempt["attemptId"] != ids.attempt
        || attempt["turnId"] != ids.output_turn
        || attempt["conversationId"] != binding.conversation_id
        || attempt["taskId"] != task
        || attempt["config"][ATTEMPT_FIELD] != json!(binding)
    {
        return Err("Automation Agent Attempt differs from its durable binding".into());
    }
    let job = controller.query("worker_job.get", json!({"user_id":owner,"task_id":task}))?;
    if job["taskId"] != task
        || job["tenantId"] != controller.tenant
        || job["payload"]["attemptId"] != ids.attempt
        || job["payload"]["turnId"] != ids.output_turn
        || job["payload"]["conversationId"] != binding.conversation_id
    {
        return Err("Automation Agent job differs from its accepted Attempt".into());
    }
    Ok(match attempt["status"].as_str() {
        Some("completed") => Child::Completed(completed_turn(controller, binding, ids)?),
        Some("failed") => Child::Failed,
        Some("cancelled" | "interrupted") if withdrawn => Child::Cancelled,
        Some("cancelled" | "interrupted") => Child::Failed,
        _ if job["status"] == "failed" => Child::Failed,
        _ if job["status"] == "cancelled" => Child::Cancelled,
        _ => {
            if withdrawn && !worker_cancellation_requested(&job) {
                let payload = json!({
                    "user_id":owner,"task_id":task,"now_ms":now_unix_ms(),"reason":"automation_agent_withdrawn",
                });
                controller
                    .ctx
                    .client
                    .command(
                        "worker_job.request_cancel",
                        payload.as_object(),
                        Some(&format!("automation-agent-withdraw:{}", ids.attempt)),
                        None,
                    )
                    .map_err(|error| error.message)?;
            }
            if attempt["status"] == "pending" {
                Child::Queued
            } else {
                Child::Running
            }
        }
    })
}
