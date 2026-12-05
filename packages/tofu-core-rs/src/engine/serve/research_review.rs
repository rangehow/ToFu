//! Resident discovery evaluation. The storage owner gives each judge slot a
//! single physical model intent and settles its actual usage with the response.

use super::*;
use crate::engine::context::estimate_messages_tokens;
use crate::engine::ports::ProviderRequest;
use crate::engine::types::{ProviderOutcome, Role};
use tofu_contracts::research_discovery::{publication_protocol, BUDGETS, RUNS};
use tofu_contracts::research_review_dispatch::{protocol, review_job_id, ReviewState, STATE};
use tofu_research::research::evaluation_resume::{retained_review_progress, ReviewProgress};
use tofu_research::research::published_resume::{prepare_atomic_publication, publication_write};

pub(super) fn execute(ctx: &ServeContext, job: &Value, job_id: &str, claim: &WorkerClaim) {
    let cancel = CancelToken::new();
    let _heartbeat = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        job_id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );
    let result = run(ctx, job, job_id, claim, &cancel);
    let (status, error) = match result {
        Ok(()) => ("succeeded", json!({})),
        Err(code) => ("failed", json!({"code":code})),
    };
    finish_worker_job(&ctx.client, job_id, claim, status, error);
}

fn run(
    ctx: &ServeContext,
    job: &Value,
    job_id: &str,
    claim: &WorkerClaim,
    cancel: &CancelToken,
) -> Result<(), String> {
    let owner = ctx.owner_user_id;
    let task = job["payload"]["researchTaskId"]
        .as_str()
        .ok_or("research_review_invalid_job")?;
    let run_key = format!("{owner}:{task}");
    let accepted = job["payload"]["recordVersion"]
        .as_u64()
        .ok_or("research_review_invalid_job")?;
    if job["userId"] != owner
        || accepted == 0
        || tofu_contracts::research_review_dispatch::scoped_task(owner, &run_key) != Some(task)
        || review_job_id(owner, task, accepted) != job_id
    {
        return Err("research_review_invalid_job".into());
    }

    let current_claim = || -> Result<(), String> {
        if !cancel.is_cancelled()
            && verify_worker_claim_state(&ctx.client, job_id, claim, now_unix_ms())
                .is_ok_and(|state| state["ok"] == true && !worker_cancellation_requested(&state))
        {
            Ok(())
        } else {
            Err("research_review_lost_claim".into())
        }
    };
    let lookup = |namespace, key: &str| {
        let payload = json!({"namespace":namespace,"key":key,"user_id":owner});
        ctx.client
            .query("record.get", payload.as_object(), None, None)
            .map_err(|error| error.code)
    };
    let command = |version: u64, producer: &str, transition: Value| {
        let payload = json!({"namespace":RUNS,"key":run_key,"user_id":owner,
        "expected_version":protocol(),"research_review":{
            "version":version,"producer_id":producer,"transition":transition
        }});
        let command_id = format!("research-review-transition:{}", random_hex(16));
        ctx.client
            .command("record.put", payload.as_object(), Some(&command_id), None)
            .map_err(|error| error.code)
    };
    let budget_key = format!("{owner}:{:x}", Sha256::digest(task.as_bytes()));
    let budget = lookup(BUDGETS, &budget_key)?;
    if budget["version"] != 1 {
        return Err("research_review_missing_budget".into());
    }
    let deadline = budget["value"]["execution_limits"]["deadline"].as_f64();

    loop {
        current_claim()?;
        let mut row = lookup(RUNS, &run_key)?;
        let version = row["version"]
            .as_u64()
            .filter(|version| *version >= accepted)
            .ok_or("research_review_missing_run")?;
        let mut record = row["value"].take();
        if record["task_id"] != task {
            return Err("research_review_missing_run".into());
        }
        if record["published_resume_v1"] == true
            && matches!(record["status"].as_str(), Some("done" | "degraded"))
        {
            return Ok(());
        }
        let judge = match retained_review_progress(&record)
            .map_err(|_| "research_review_unverified_input")?
        {
            ReviewProgress::Invoke(judge) => judge,
            ReviewProgress::AwaitingSettlement => {
                return Err("research_review_usage_unconfirmed".into())
            }
            ReviewProgress::NeedsRevision(_) => {
                return Err("research_review_revision_required".into())
            }
            ReviewProgress::Checkpoint(stage) => {
                record["checkpoint"]["stages"]["evaluate"] = stage;
                return publish(ctx, task, &run_key, version, record);
            }
        };
        let messages = judge
            .messages
            .iter()
            .map(|message| {
                let role = match message["role"].as_str() {
                    Some("system") => Role::System,
                    Some("user") => Role::User,
                    _ => return Err("research_review_unverified_input"),
                };
                let content = message["content"]
                    .as_str()
                    .ok_or("research_review_unverified_input")?;
                Ok(Message::text(role, content))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let estimated = estimate_messages_tokens(&messages)
            .checked_add(judge.max_output_tokens)
            .ok_or("research_review_unverified_input")?;
        let configuration = json!({
            "temperature":judge.temperature,"max_tokens":judge.max_output_tokens,
            "reasoning":{"thinking_enabled":judge.reasoning_enabled}
        });
        let mut provider = build_provider_from_config(
            ctx,
            configuration
                .as_object()
                .expect("Research model configuration"),
            &judge.model,
            None,
            job_id,
            job_id,
        )
        .map_err(|_| "research_review_provider_unavailable")?;
        let target = provider
            .routes
            .get_mut(&judge.model)
            .ok_or("research_review_provider_unavailable")?;
        if !target
            .first()
            .is_some_and(|route| route.protocol == Protocol::OpenAi)
            || judge.reasoning_enabled
        {
            return Err("research_review_unverified_provider_usage".into());
        }
        target.truncate(1);
        // The durable journal authorizes one physical request. A transport
        // error or a dropped acknowledgement can still describe paid work.
        let state = &record["checkpoint"][STATE];
        let producer = if state.is_null() {
            random_hex(16)
        } else {
            serde_json::from_value::<ReviewState>(state.clone())
                .map_err(|_| "research_review_unverified_input")?
                .producer_id
        };
        current_claim()?;
        let nonce = random_hex(16);
        let intent = command(
            version,
            &producer,
            json!({"reserve":{
                "slot":judge.slot,"request_digest":judge.request_digest,"nonce":nonce,
                "reserved_tokens":estimated
            }}),
        )?;
        let next_version = intent["version"]
            .as_u64()
            .filter(|next| Some(*next) == version.checked_add(1))
            .ok_or("research_review_unacknowledged_intent")?;
        let ordinal = intent["attempt_ordinal"]
            .as_u64()
            .ok_or("research_review_unacknowledged_intent")?;
        if intent["changed"] != true {
            return Err("research_review_unacknowledged_intent".into());
        }
        current_claim()?;
        if deadline.is_some_and(|deadline| now_unix_ms() as f64 / 1000.0 >= deadline) {
            return Err("research_review_deadline_elapsed".into());
        }
        let request = ProviderRequest {
            allow_tools: true,
            model: judge.model.clone(),
            messages,
            round: 1,
        };
        let response = provider.stream_metered_chat_once(&request, cancel);
        let ProviderOutcome::Completed {
            text,
            mut usage,
            finish_reason,
            tool_calls,
            ..
        } = response
        else {
            return Err("research_review_usage_unconfirmed".into());
        };
        let input = usage["prompt_tokens"]
            .as_u64()
            .ok_or("research_review_usage_unconfirmed")?;
        let output = usage["completion_tokens"]
            .as_u64()
            .ok_or("research_review_usage_unconfirmed")?;
        let total = usage["total_tokens"]
            .as_u64()
            .ok_or("research_review_usage_unconfirmed")?;
        if input.checked_add(output) != Some(total) {
            return Err("research_review_usage_unconfirmed".into());
        }
        usage["calls"] = json!(1);
        let usable = finish_reason == "stop" && tool_calls.is_empty();
        let response = if usable {
            json!(text)
        } else {
            json!({"unusable_response":text,"finish_reason":finish_reason})
        };
        // Record actual usage even if the HTTP caller disconnected or the
        // model returned a rubric that cannot be used.
        let receipt = command(
            next_version,
            &producer,
            json!({"settle":{
                "slot":judge.slot,"request_digest":judge.request_digest,"nonce":nonce,"attempt_ordinal":ordinal,
                "model":judge.model,"response":response,"usage":usage
            }}),
        )?;
        if receipt["attempt_ordinal"] != ordinal || receipt["changed"] != true {
            return Err("research_review_unacknowledged_settlement".into());
        }
        if !usable {
            return Err("research_review_unusable_response".into());
        }
    }
}

fn publish(
    ctx: &ServeContext,
    task: &str,
    key: &str,
    version: u64,
    mut record: Value,
) -> Result<(), String> {
    let owner = ctx.owner_user_id;
    let now = now_unix_ms();
    let prepared = prepare_atomic_publication(&record, owner, now / 1000)
        .map_err(|_| "research_review_unverified_publication")?;
    record["checkpoint"]["stages"]["publish"] = prepared.checkpoint;
    let index = record["created_at"]
        .as_u64()
        .and_then(|t| 9_999_999_999_999_u64.checked_sub(t))
        .ok_or("research_review_unverified_publication")?;
    let index_key = format!("{owner}:{index:013}:{task}");
    let lookup = json!({"namespace":"research.run_index.v1","key":index_key,"user_id":owner});
    let current = ctx
        .client
        .query("record.get", lookup.as_object(), None, None)
        .map_err(|error| error.code)?;
    let index_version = if current.is_null() {
        0
    } else if current["value"]["task_id"] == task {
        current["version"]
            .as_u64()
            .ok_or("research_review_unverified_publication")?
    } else {
        return Err("research_review_unverified_publication".into());
    };
    let payload = publication_write(
        record,
        prepared.result,
        Some(prepared.artifacts),
        key,
        owner,
        version,
        index_version,
        publication_protocol(),
        i64::try_from(now).unwrap_or(i64::MAX),
    );
    let cmd_id = format!("research-review-publish:{}", random_hex(16));
    let receipt = ctx
        .client
        .command("record.put", Some(&payload), Some(&cmd_id), None);
    if receipt.as_ref().is_ok_and(|receipt| {
        receipt[0]["key"] == key
            && receipt[0]["version"].as_u64() == version.checked_add(1)
            && receipt[1]["key"] == index_key
            && receipt[1]["version"].as_u64() == index_version.checked_add(1)
            && receipt[2]["saved"] == true
            && receipt[3]["saved"] == true
    }) {
        return Ok(());
    }
    let lookup = json!({"namespace":RUNS,"key":key,"user_id":owner});
    if ctx
        .client
        .query("record.get", lookup.as_object(), None, None)
        .is_ok_and(|row| {
            row["value"]["task_id"] == task
                && row["value"]["published_resume_v1"] == true
                && matches!(row["value"]["status"].as_str(), Some("done" | "degraded"))
        })
    {
        return Ok(());
    }
    Err(receipt.err().map_or_else(
        || "research_review_unacknowledged_publication".into(),
        |error| error.code,
    ))
}
